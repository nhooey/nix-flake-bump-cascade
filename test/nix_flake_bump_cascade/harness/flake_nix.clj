(ns nix-flake-bump-cascade.harness.flake-nix
  "A flake's `flake.nix`: written from its inputs, and its inputs read
  back with a parser of the attribute-set subset of Nix that a
  `flake.nix` declares them in. Pure."
  (:require
   [clojure.string :as str]
   [nix-flake-bump-cascade.harness.lock :as lock]))

(defn- nix-string
  "`s` as a Nix string literal."
  [s]
  (str "\"" (str/escape s {\" "\\\"" \\ "\\\\" \$ "\\$" \newline "\\n"}) "\""))

(defn write
  "A `flake.nix` described by `description`, declaring `inputs`, a map of
  input name to an input as `harness.lock/input` takes it, sorted by
  name, with empty outputs."
  [description inputs]
  (let [line (fn [path value] (str "    " (str/join "." path) " = " value ";\n"))
        lines (mapcat (fn [[n x]]
                        (let [spec (lock/input x)
                              n (nix-string n)]
                          (if (:follows spec)
                            [(line [n "follows"] (nix-string (:follows spec)))]
                            (concat [(line [n "url"] (nix-string (lock/url spec)))]
                                    (when (false? (:flake spec)) [(line [n "flake"] "false")])
                                    (map (fn [[s {:keys [follows]}]]
                                           (line [n "inputs" (nix-string s) "follows"] (nix-string follows)))
                                         (sort-by key (:inputs spec)))))))
                      (sort-by key inputs))]
    (str "{\n"
         "  description = " (nix-string description) ";\n"
         (when (seq lines) (str "  inputs = {\n" (str/join lines) "  };\n"))
         "  outputs = _: { };\n"
         "}\n")))

;; Errors, each a `:nix-error` with the parser's own message: where Nix
;; refuses the text too, though Nix's message names the file, line and
;; column, and where Nix takes what the stub doesn't.

(defn- nix-error [message] (throw (ex-info (str "error: " message) {:nix-error true})))

;; Tokens.

(defn- ident-start? [c] (or (Character/isLetter (char c)) (= \_ c)))
(defn- ident-char? [c] (or (Character/isLetterOrDigit (char c)) (#{\_ \' \-} c)))

(defn- after-interpolation
  "The index after the `}` that closes the `${` at `i` of `s`."
  [s i]
  (loop [j (+ i 2)
         depth 1]
    (cond
      (>= j (count s)) (nix-error "unterminated ${ in flake.nix")
      (= \{ (.charAt s j)) (recur (inc j) (inc depth))
      (= \} (.charAt s j)) (if (= 1 depth) (inc j) (recur (inc j) (dec depth)))
      :else (recur (inc j) depth))))

(defn- read-string-token
  "The string literal starting after the quote at `i` of `s`: its token,
  `[:interpolated]` when it holds a `${…}`, and the index after its
  closing quote. `$${` is two dollars and a brace, as Nix reads it."
  [s i]
  (loop [i i
         out (StringBuilder.)
         interpolated? false]
    (when (>= i (count s)) (nix-error "unterminated string in flake.nix"))
    (let [c (.charAt s i)]
      (cond
        (= \" c) [(if interpolated? [:interpolated] [:string (str out)]) (inc i)]
        (= \\ c) (let [e (or (get s (inc i)) (nix-error "unterminated string in flake.nix"))]
                   (recur (+ i 2) (.append out (case e \n \newline \t \tab \r \return e)) interpolated?))
        (and (= \$ c) (= \$ (get s (inc i)))) (recur (+ i 2) (.append out "$$") interpolated?)
        (and (= \$ c) (= \{ (get s (inc i)))) (recur (after-interpolation s i) out true)
        :else (recur (inc i) (.append out c) interpolated?)))))

(defn- strip-indentation
  "The raw text of an indented string as Nix strips it: its first line
  dropped when it holds only spaces, its last line emptied when it holds
  only spaces, and the least indentation, in spaces, of the lines that
  hold anything but spaces taken from each line. A tab is text, not
  indentation."
  [raw]
  (let [spaces-only? #(re-matches #" *" %)
        lines (vec (str/split raw #"\n" -1))
        lines (if (and (next lines) (spaces-only? (first lines))) (subvec lines 1) lines)
        lines (if (and (next lines) (spaces-only? (peek lines))) (conj (pop lines) "") lines)
        indent (fn [line] (count (take-while #(= \space %) line)))
        least (reduce min Integer/MAX_VALUE (map indent (remove spaces-only? lines)))]
    (str/join "\n" (map #(subs % (min (indent %) least)) lines))))

(defn- unescape-indented
  "The text of an indented string's stripped raw text: `'''` is `''`,
  `''$` is `$`, and `''\\` escapes the character after it."
  [raw]
  (loop [i 0
         out (StringBuilder.)]
    (if (>= i (count raw))
      (str out)
      (if (str/starts-with? (subs raw i) "''")
        (let [e (get raw (+ i 2))]
          (case e
            \' (recur (+ i 3) (.append out "''"))
            \$ (recur (+ i 3) (.append out "$"))
            \\ (recur (+ i 4) (.append out (case (get raw (+ i 3)) \n \newline \t \tab \r \return (get raw (+ i 3)))))
            (recur (inc i) (.append out \'))))
        (recur (inc i) (.append out (.charAt raw i)))))))

(defn- read-indented-token
  "The indented string starting after the `''` at `i` of `s`: its token,
  `[:interpolated]` when it holds a `${…}`, and the index after its
  closing `''`. `$${` is two dollars and a brace, as Nix reads it."
  [s i]
  (loop [j i
         interpolated? false]
    (when (>= j (count s)) (nix-error "unterminated indented string in flake.nix"))
    (cond
      (str/starts-with? (subs s j) "''")
      (case (get s (+ j 2))
        (\' \$) (recur (+ j 3) interpolated?)
        \\ (recur (+ j 4) interpolated?)
        [(if interpolated?
           [:interpolated]
           [:string (unescape-indented (strip-indentation (subs s i j)))])
         (+ j 2)])
      (str/starts-with? (subs s j) "$$") (recur (+ j 2) interpolated?)
      (str/starts-with? (subs s j) "${") (recur (after-interpolation s j) true)
      :else (recur (inc j) interpolated?))))

(defn tokens
  "The tokens of the Nix text `s`: `[:string v]`, `[:interpolated]` for
  a string holding a `${…}`, `[:ident v]` and `[:punct c]`, comments and
  whitespace left out."
  [s]
  (loop [i 0
         out []]
    (if (>= i (count s))
      out
      (let [c (.charAt s i)]
        (cond
          (Character/isWhitespace c) (recur (inc i) out)
          (= \# c) (recur (let [j (str/index-of s "\n" i)] (if j (inc j) (count s))) out)
          (and (= \/ c) (= \* (get s (inc i)))) (recur (+ 2 (or (str/index-of s "*/" (+ i 2)) (count s))) out)
          (= \" c) (let [[token j] (read-string-token s (inc i))] (recur j (conj out token)))
          (and (= \' c) (= \' (get s (inc i))))
          (let [[token j] (read-indented-token s (+ i 2))] (recur j (conj out token)))
          (ident-start? c) (let [j (loop [j i] (if (and (< j (count s)) (ident-char? (.charAt s j))) (recur (inc j)) j))]
                             (recur j (conj out [:ident (subs s i j)])))
          :else (recur (inc i) (conj out [:punct c])))))))

;; The parser: an attribute set of bindings `path = value;`, a value a
;; string, a Boolean, an attribute set, or anything else, which Nix must
;; evaluate, skipped to its `;`.

(declare parse-attrset)

(defn- parse-path [toks]
  (loop [toks toks
         path []]
    (let [[[kind v] & more] toks]
      (if-not (#{:ident :string} kind)
        (nix-error (str "flake.nix: expected an attribute name, got " (pr-str (or v kind))))
        (let [path (conj path v)
              [[k2 v2] & after] more]
          (if (and (= :punct k2) (= \. v2))
            (recur after path)
            [path more]))))))

(defn- skip-value
  "The tokens after the value at the head of `toks`, up to its `;`: one
  outside every bracket, `let … in` and `with …;` or `assert …;`."
  [toks]
  (loop [toks toks
         depth 0
         open ()]
    (let [[[kind v] & more] toks
          top-level? (zero? depth)]
      (cond
        (nil? kind) (nix-error "flake.nix: a binding has no ;")
        (and (= :punct kind) top-level? (= \; v))
        (case (first open)
          nil toks
          :with (recur more depth (rest open))
          (recur more depth open))
        (and (= :punct kind) (#{\{ \( \[} v)) (recur more (inc depth) open)
        (and (= :punct kind) (#{\} \) \]} v)) (recur more (dec depth) open)
        (and (= :ident kind) top-level? (= "let" v)) (recur more depth (cons :let open))
        (and (= :ident kind) top-level? (= "in" v) (= :let (first open))) (recur more depth (rest open))
        (and (= :ident kind) top-level? (#{"with" "assert"} v)) (recur more depth (cons :with open))
        :else (recur more depth open)))))

(defn- after-braces
  "The tokens after the `}` that closes the `{` at the head of `toks`."
  [toks]
  (loop [[[kind v] & more :as toks] (rest toks)
         depth 1]
    (cond
      (nil? kind) toks
      (and (= :punct kind) (= \{ v)) (recur more (inc depth))
      (and (= :punct kind) (= \} v)) (if (= 1 depth) more (recur more (dec depth)))
      :else (recur more depth))))

(def ^:private end [:punct \;])

(defn- parse-value
  "`[value rest]`: a string, a Boolean, `::null`, a vector of `[path
  value]` bindings for an attribute set, `rec` or not, standing alone, or
  `::other` for any value Nix must evaluate: a string holding a `${…}`, a
  set joined to another with `//`, a function, and every other
  expression."
  [toks]
  (let [[[kind v] & more] toks
        set-at (fn [toks]
                 (when (and (= [:punct \{] (first toks))
                            (not (#{[:punct \:] [:punct \@]} (first (after-braces toks)))))
                   toks))]
    (cond
      (and (= :string kind) (= end (first more))) [v more]
      (and (= :ident kind) (#{"true" "false"} v) (= end (first more))) [(= "true" v) more]
      (and (= :ident kind) (= "null" v) (= end (first more))) [::null more]
      (or (set-at toks) (and (= [:ident "rec"] [kind v]) (set-at more)))
      (let [[bindings after] (parse-attrset (or (set-at toks) more))]
        (if (= end (first after))
          [bindings after]
          [::other (skip-value after)]))
      :else [::other (skip-value toks)])))

(defn- parse-attrset
  "`[bindings rest]` for the attribute set at the head of `toks`, each
  binding `[path value]`, nested sets flattened into longer paths."
  [toks]
  (loop [toks (rest toks)
         bindings []]
    (let [[[kind v] & more] toks]
      (cond
        (nil? kind) (nix-error "flake.nix: an attribute set has no }")
        (and (= :punct kind) (= \} v)) [bindings more]
        (and (= :ident kind) (= "inherit" v)) (recur (rest (skip-value more)) bindings)
        :else
        (let [[path after-path] (parse-path toks)
              _ (when-not (= [:punct \=] (first after-path))
                  (nix-error (str "flake.nix: expected = after " (str/join "." path))))
              [value after-value] (parse-value (rest after-path))
              after-value (if (= end (first after-value)) (rest after-value) after-value)]
          (recur after-value
                 (into bindings (if (vector? value)
                                  (map (fn [[p v]] [(into path p) v]) value)
                                  [[path value]]))))))))

(defn bindings
  "The bindings of the `flake.nix` text `s`, each `[path value]`, a
  value a string, a Boolean, `::null` or `::other`."
  [s]
  (let [toks (tokens s)]
    (when-not (= [:punct \{] (first toks))
      (nix-error "flake.nix: expected an attribute set"))
    (first (parse-attrset toks))))

;; The inputs.

(defn- type-name [v]
  (cond (string? v) "a string" (boolean? v) "a Boolean" (= ::null v) "null" :else "a thunk"))

(defn- expect
  "Throws a `:nix-error` unless `v`, bound at `path`, is what `pred`
  takes, where Nix refuses it too."
  [pred wanted path v]
  (when-not (pred v)
    (nix-error (str "expected " wanted " but got " (type-name v) " at " (str/join "." path)))))

(defn- declare-input
  "`acc`, the inputs declared so far by name, with the binding of `path`,
  below `inputs`, to `v`: a `url`, `follows` or `flake` of an input, or a
  `follows` of an input's own input. Nix refuses a value it must
  evaluate where it wants a set, a string or a Boolean; the stub
  refuses, by name, what Nix takes and the stub doesn't."
  [acc path v]
  (let [where (cons "inputs" path)
        [n attr s sub-attr & deeper] path]
    (cond
      (or (nil? n) (nil? attr)) (expect (constantly false) "a set" where v)
      (= "url" attr) (do (expect string? "a string" where v) (assoc-in acc [n :url] v))
      (= "follows" attr) (do (expect string? "a string" where v) (assoc-in acc [n :follows] v))
      (= "flake" attr) (do (expect boolean? "a Boolean" where v) (assoc-in acc [n :flake] v))
      (and (= "inputs" attr) (nil? s)) (expect (constantly false) "a set" where v)
      (and (= "inputs" attr) (= "follows" sub-attr) (nil? deeper))
      (do (expect string? "a string" where v) (assoc-in acc [n :inputs s] {:follows v}))
      (= "inputs" attr)
      (nix-error (str "the nix stub takes only the follows of an input's own input, not "
                      (str/join "." where)))
      :else
      (nix-error (str "the nix stub takes an input's url, follows, flake and inputs, not "
                      (str/join "." where))))))

(defn inputs
  "The inputs the `flake.nix` text `s` declares, by name, each as
  `harness.lock/input` takes it: `{:follows path}`, or the input its
  `url` names, with its `:inputs` follows and `:flake false` for one that
  isn't a flake. Throws `{:nix-error true}` where Nix refuses the text,
  and where it declares what the stub doesn't take."
  [s]
  (let [declared (reduce (fn [acc [path v]]
                           (if (= "inputs" (first path))
                             (declare-input acc (vec (rest path)) v)
                             acc))
                         {}
                         (bindings s))]
    (into {}
          (map (fn [[n {:keys [url follows inputs flake]}]]
                 [n (cond
                      follows {:follows follows}
                      url (let [spec (or (lock/spec-of-url url)
                                         (nix-error (str "flake.nix: input " n "'s url " url " isn't github: or git+")))]
                            (cond-> spec
                              inputs (assoc :inputs inputs)
                              (false? flake) (assoc :flake false)))
                      :else (nix-error (str "flake.nix: input " n " has no url")))]))
          declared)))
