(ns nix-flake-bump-cascade.harness.flake-nix-test
  (:require
   [clojure.string :as str]
   [clojure.test :refer [deftest is testing]]
   [nix-flake-bump-cascade.harness.flake-nix :as flake-nix]))

(defn- fixture
  "The text of the `flake.nix` fixture `name` under
  `test/resources/harness/flake-nix/`."
  [name]
  (slurp (str "test/resources/harness/flake-nix/" name)))

(def inputs
  {"b" {:repository "o/b" :type "git"}
   "a" "o/a"
   "mid" {:repository "o/mid" :inputs {"base" {:follows "a"}}}
   "base" {:follows "mid/base"}})

(deftest a-flake-nix-names-each-input
  (is (= (fixture "written.nix") (flake-nix/write "o/n" inputs))))

(deftest the-inputs-read-back
  (is (= {"a" {:type "github" :repository "o/a"}
          "b" {:type "git" :repository "o/b" :url "ssh://git@github.com/o/b"}
          "mid" {:type "github" :repository "o/mid" :inputs {"base" {:follows "a"}}}
          "base" {:follows "mid/base"}}
         (flake-nix/inputs (flake-nix/write "o/n" inputs)))))

(deftest inputs-are-read-in-every-form-nix-takes
  (testing "nested sets, dotted paths, comments and other values"
    (is (= {"nixpkgs" {:type "github" :repository "NixOS/nixpkgs" :ref "nixos-unstable"}
            "x" {:type "github" :repository "o/x" :dir "sub"}
            "y" {:type "git" :repository "o/y" :url "ssh://git@github.com/o/y" :ref "main"}}
           (flake-nix/inputs (fixture "every-form.nix"))))))

(deftest a-broken-flake-nix-is-an-error
  (is (thrown? clojure.lang.ExceptionInfo (flake-nix/inputs (fixture "missing-semicolon.nix"))))
  (is (thrown? clojure.lang.ExceptionInfo (flake-nix/inputs (fixture "follows-without-url.nix")))))

(deftest indented-strings-are-read-as-nix-reads-them
  (is (= [[:string "a$b''c\\d\n"]] (flake-nix/tokens "''a''$b'''c''\\\\d''\\n''")))
  (is (= [[:string "one\n  two\n"]] (flake-nix/tokens "''\n    one\n      two\n  ''")))
  (is (= {"a" {:type "github" :repository "o/a" :ref "main"}}
         (flake-nix/inputs (fixture "indented-url.nix"))))
  (testing "a last line of only spaces is dropped"
    (is (= [[:string "one\n"]] (flake-nix/tokens "''\n  one\n    ''"))))
  (testing "a first line is dropped only when it holds only spaces"
    (is (= [[:string "\t\n  one\n"]] (flake-nix/tokens "''\t\n  one\n''"))))
  (testing "a tab is text, not indentation"
    (is (= [[:string "  a\n\t\n"]] (flake-nix/tokens "''\n    a\n  \t\n''")))))

(deftest two-dollars-are-text-in-either-string
  (is (= [[:string "a$${b}"]] (flake-nix/tokens "\"a$${b}\"")))
  (is (= [[:string "a$${b}"]] (flake-nix/tokens "''a$${b}''")))
  (testing "and a third begins an interpolation"
    (is (= [[:interpolated]] (flake-nix/tokens "\"a$$${b}\"")))
    (is (= [[:interpolated]] (flake-nix/tokens "''a$$${b}''"))))
  (testing "as does one after an escaped dollar"
    (is (= [[:interpolated]] (flake-nix/tokens "''a''$${b}''")))))

(deftest an-unterminated-string-is-the-parser-s-error
  (doseq [text ["\"abc\\" "\"abc" "''abc''\\" "''abc"]]
    (is (:nix-error (ex-data (try (flake-nix/tokens text) nil
                                  (catch clojure.lang.ExceptionInfo e e))))
        text)))

(deftest an-input-that-isn-t-a-flake-is-read-and-written
  (let [inputs {"a" {:type "github" :repository "o/a" :flake false}}]
    (is (= inputs (flake-nix/inputs (fixture "not-a-flake.nix"))))
    (is (= inputs (flake-nix/inputs (flake-nix/write "o/n" inputs))))))

(defn- refusal [name]
  (try (flake-nix/inputs (fixture name)) nil
       (catch clojure.lang.ExceptionInfo e
         (when (:nix-error (ex-data e)) (ex-message e)))))

(deftest a-rec-set-of-inputs-is-read
  (is (= {"a" {:type "github" :repository "o/a"}} (flake-nix/inputs (fixture "rec-inputs.nix")))))

(deftest what-nix-refuses-is-refused-with-the-parser-s-own-message
  (is (= "error: expected a string but got a thunk at inputs.a.url" (refusal "interpolated-url.nix")))
  (is (= "error: expected a string but got a thunk at inputs.a.url" (refusal "interpolated-indented-url.nix")))
  (is (= "error: expected a set but got a thunk at inputs" (refusal "joined-inputs.nix")))
  (is (= "error: expected a Boolean but got a string at inputs.a.flake" (refusal "string-flake.nix")))
  (is (= "error: expected a string but got null at inputs.a.url" (refusal "null-url.nix")))
  (testing "an escaped ${ is text"
    (is (= [[:string "${x}"]] (flake-nix/tokens "\"\\${x}\"")))
    (is (= [[:string "${x}"]] (flake-nix/tokens "''''${x}''")))))

(deftest what-the-stub-doesn-t-take-is-refused-by-name
  (testing "though Nix takes each"
    (is (str/includes? (refusal "deeper-follows.nix") "inputs.a.inputs.b.inputs.c.follows"))
    (is (str/includes? (refusal "transitive-url.nix") "inputs.a.inputs.b.url"))
    (is (str/includes? (refusal "input-attributes.nix") "inputs.a.type"))))
