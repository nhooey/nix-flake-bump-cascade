(ns nix-flake-bump-cascade.template-test
  (:require [clojure.test :refer [deftest is testing]]
            [nix-flake-bump-cascade.template :as template]))

(deftest parse-splits-text-and-fields
  (is (= ["Bump " {:field "inputs"}] (template/parse "Bump {inputs}")))
  (is (= [{:field "old"} " → " {:field "new"}] (template/parse "{old} → {new}")))
  (is (= [] (template/parse ""))))

(deftest doubled-braces-are-literal
  (is (= ["{x} " {:field "inputs"} " }"] (template/parse "{{x}} {inputs} }}"))))

(deftest malformed-templates-are-errors
  (testing "an unclosed field"
    (is (:error (template/parse "Bump {inputs"))))
  (testing "a lone closing brace"
    (is (:error (template/parse "Bump inputs}"))))
  (testing "an empty field"
    (is (:error (template/parse "Bump {}"))))
  (testing "a field that isn't a name"
    (is (:error (template/parse "Bump {in puts}")))))

(deftest fields-lists-each-once-in-order
  (is (= ["new" "old"] (template/fields (template/parse "{new} {old} {new}")))))

(deftest render-fills-fields
  (is (= "Bump a, b" (template/render (template/parse "Bump {inputs}") {"inputs" "a, b"}))))
