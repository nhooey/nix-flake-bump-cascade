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
  (let [line (fn [path value] (str "    " (str/join "." path) " = " (nix-string value) ";\n"))
        lines (mapcat (fn [[n x]]
                        (let [spec (lock/input x)
                              n (nix-string n)]
                          (if (:follows spec)
                            [(line [n "follows"] (:follows spec))]
                            (cons (line [n "url"] (lock/url spec))
                                  (map (fn [[s {:keys [follows]}]] (line [n "inputs" (nix-string s) "follows"] follows))
                                       (sort-by key (:inputs spec)))))))
                      (sort-by key inputs))]
    (str "{\n"
         "  description = " (nix-string description) ";\n"
         (when (seq lines) (str "  inputs = {\n" (str/join lines) "  };\n"))
         "  outputs = _: { };\n"
         "}\n")))

;; Tokens.

(defn- ident-start? [c] (or (Character/isLetter (char c)) (= \_ c)))
(defn- ident-char? [c] (or (Character/isLetterOrDigit (char c)) (#{\_ \' \-} c)))

(defn- read-string-token
  "The string literal starting after the quote at `i` of `s`, and the
  index after its closing quote."
  [s i]
  (loop [i i
         out (StringBuilder.)]
    (when (>= i (count s)) (throw (ex-info "unterminated string in flake.nix" {})))
    (let [c (.charAt s i)]
      (cond
        (= \" c) [(str out) (inc i)]
        (= \\ c) (let [e (.charAt s (inc i))]
                   (recur (+ i 2) (.append out (case e \n \newline \t \tab \r \return e))))
        :else (recur (inc i) (.append out c))))))

(defn tokens
  "The tokens of the Nix text `s`: `[:string v]`, `[:ident v]` and
  `[:punct c]`, comments and whitespace left out."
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
          (= \" c) (let [[v j] (read-string-token s (inc i))] (recur j (conj out [:string v])))
          (ident-start? c) (let [j (loop [j i] (if (and (< j (count s)) (ident-char? (.charAt s j))) (recur (inc j)) j))]
                             (recur j (conj out [:ident (subs s i j)])))
          :else (recur (inc i) (conj out [:punct c])))))))

;; The parser: an attribute set of bindings `path = value;`, a value a
;; string, an attribute set, or anything else, skipped to its `;`.

(declare parse-attrset)

(defn- parse-path [toks]
  (loop [toks toks
         path []]
    (let [[[kind v] & more] toks]
      (if-not (#{:ident :string} kind)
        (throw (ex-info (str "flake.nix: expected an attribute name, got " (pr-str v)) {}))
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
        (nil? kind) (throw (ex-info "flake.nix: a binding has no ;" {}))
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

(defn- parse-value
  "`[value rest]`: a string, a vector of `[path value]` bindings for an
  attribute set, or `::other`, a function's set pattern among them."
  [toks]
  (let [[[kind v] & more] toks]
    (cond
      (and (= :string kind) (= [:punct \;] (first more))) [v more]
      (and (= :punct kind) (= \{ v) (not (#{[:punct \:] [:punct \@]} (first (after-braces toks)))))
      (parse-attrset toks)
      :else [::other (skip-value toks)])))

(defn- parse-attrset
  "`[bindings rest]` for the attribute set at the head of `toks`, each
  binding `[path value]`, nested sets flattened into longer paths."
  [toks]
  (loop [toks (rest toks)
         bindings []]
    (let [[[kind v] & more] toks]
      (cond
        (nil? kind) (throw (ex-info "flake.nix: an attribute set has no }" {}))
        (and (= :punct kind) (= \} v)) [bindings more]
        (and (= :ident kind) (= "inherit" v)) (recur (rest (skip-value more)) bindings)
        :else
        (let [[path after-path] (parse-path toks)
              _ (when-not (= [:punct \=] (first after-path))
                  (throw (ex-info (str "flake.nix: expected = after " (str/join "." path)) {})))
              [value after-value] (parse-value (rest after-path))
              after-value (if (= [:punct \;] (first after-value)) (rest after-value) after-value)]
          (recur after-value
                 (into bindings (if (vector? value)
                                  (map (fn [[p v]] [(into path p) v]) value)
                                  [[path value]]))))))))

(defn bindings
  "The bindings of the `flake.nix` text `s`, each `[path value]`, a
  value a string or `::other`."
  [s]
  (let [toks (tokens s)]
    (when-not (= [:punct \{] (first toks))
      (throw (ex-info "flake.nix: expected an attribute set" {})))
    (first (parse-attrset toks))))

(defn inputs
  "The inputs the `flake.nix` text `s` declares, by name, each as
  `harness.lock/input` takes it: `{:follows path}`, or the input its
  `url` names, with its `:inputs` follows."
  [s]
  (let [declared (reduce (fn [acc [path v]]
                           (if (string? v)
                             (case (count path)
                               3 (let [[top n attr] path]
                                   (cond-> acc
                                     (and (= "inputs" top) (#{"url" "follows"} attr))
                                     (assoc-in [n (keyword attr)] v)))
                               5 (let [[top n mid s attr] path]
                                   (cond-> acc
                                     (and (= "inputs" top) (= "inputs" mid) (= "follows" attr))
                                     (assoc-in [n :inputs s] {:follows v})))
                               acc)
                             acc))
                         {}
                         (bindings s))]
    (into {}
          (map (fn [[n {:keys [url follows inputs]}]]
                 [n (cond
                      follows {:follows follows}
                      url (let [spec (or (lock/spec-of-url url)
                                         (throw (ex-info (str "flake.nix: input " n "'s url " url " isn't github: or git+") {})))]
                            (cond-> spec inputs (assoc :inputs inputs)))
                      :else (throw (ex-info (str "flake.nix: input " n " has no url") {})))]))
          declared)))
