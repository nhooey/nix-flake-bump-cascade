(ns nix-flake-bump-cascade.rewrite
  "Applies `rewrite-inputs` to a `flake.nix` file: replaces each renamed
  repository's old URL with its new repository, and replaces each renamed
  input name with its new name wherever the file names it, without
  touching comments or unrelated identifiers. Pure."
  (:require [clojure.string :as str])
  (:import (java.util.regex Pattern)))

(defn- ident-start? [c]
  (or (Character/isLetter (char c)) (= \_ c)))

(defn- ident-part? [c]
  (or (Character/isLetterOrDigit (char c)) (#{\_ \- \'} c)))

(defn- scan-double-string [^String s i]
  (let [n (count s)]
    (loop [j (inc i)]
      (cond
        (>= j n) n
        (= \\ (.charAt s j)) (recur (+ j 2))
        (= \" (.charAt s j)) (inc j)
        :else (recur (inc j))))))

(defn- scan-indented-string [^String s i]
  (let [n (count s)]
    (loop [j (+ i 2)]
      (cond
        (>= j n) n
        (and (= \' (.charAt s j)) (< (inc j) n) (= \' (.charAt s (inc j))))
        (let [after (+ j 2)]
          (if (and (< after n) (#{\' \$ \\} (.charAt s after)))
            (recur (inc after))
            after))
        :else (recur (inc j))))))

(defn- scan-line-comment [^String s i]
  (let [nl (.indexOf s "\n" (int i))]
    (if (neg? nl) (count s) nl)))

(defn- scan-block-comment [^String s i]
  (let [end (.indexOf s "*/" (int (+ i 2)))]
    (if (neg? end) (count s) (+ end 2))))

(defn- scan-ident [^String s i]
  (let [n (count s)]
    (loop [j (inc i)]
      (if (and (< j n) (ident-part? (.charAt s j)))
        (recur (inc j))
        j))))

(defn tokenize
  "Splits Nix source `s` into tokens `{:type :text}`, where `:type` is
  `:string`, `:indented-string`, `:comment`, `:ident` or `:other`."
  [^String s]
  (let [n (count s)]
    (loop [i 0, acc []]
      (if (>= i n)
        acc
        (let [c (.charAt s i)
              next-c (when (< (inc i) n) (.charAt s (inc i)))]
          (cond
            (= \" c)
            (let [j (scan-double-string s i)]
              (recur j (conj acc {:type :string :text (subs s i j)})))

            (and (= \' c) (= \' next-c))
            (let [j (scan-indented-string s i)]
              (recur j (conj acc {:type :indented-string :text (subs s i j)})))

            (= \# c)
            (let [j (scan-line-comment s i)]
              (recur j (conj acc {:type :comment :text (subs s i j)})))

            (and (= \/ c) (= \* next-c))
            (let [j (scan-block-comment s i)]
              (recur j (conj acc {:type :comment :text (subs s i j)})))

            (ident-start? c)
            (let [j (scan-ident s i)]
              (recur j (conj acc {:type :ident :text (subs s i j)})))

            :else
            (recur (inc i) (conj acc {:type :other :text (str c)}))))))))

(defn- rewrite-url-in-string
  "Replaces `old-repo` with `new-repo` in a GitHub flake URL string
  (case-insensitive on `old-repo`), preserving scheme, `.git`, ref and
  query parameters."
  [text old-repo new-repo]
  (let [quoted (Pattern/quote old-repo)
        ;; Match github:<old-repo> or github.com/<old-repo> bounded by end, /, ?, #, ", or .git
        pat (re-pattern (str "(?i)(github:|github\\.com/)" quoted "(?=(?:\\.git)?(?:[/?#\"]|$))"))]
    (str/replace text pat (fn [[_ prefix]] (str prefix new-repo)))))

(defn- rewrite-follows-path
  "Replaces any path segment equal to a key in `input-names` with its new
  name inside a double-quoted follows path like `\"old/sub\"`."
  [inner input-names]
  (let [parts (str/split inner #"/" -1)]
    (str/join "/" (map #(get input-names % %) parts))))

(defn- prev-non-ws [tokens idx]
  (loop [i (dec idx)]
    (when (>= i 0)
      (let [{:keys [type text] :as tok} (nth tokens i)]
        (if (or (= :comment type) (and (= :other type) (str/blank? text)))
          (recur (dec i))
          [i tok])))))

(defn- next-non-ws [tokens idx]
  (let [n (count tokens)]
    (loop [i (inc idx)]
      (when (< i n)
        (let [{:keys [type text] :as tok} (nth tokens i)]
          (if (or (= :comment type) (and (= :other type) (str/blank? text)))
            (recur (inc i))
            [i tok]))))))

(defn- follows-value?
  "Whether the string token at `idx` is the right-hand side of `follows = \"...\"`."
  [tokens idx]
  (when-let [[eq-idx eq-tok] (prev-non-ws tokens idx)]
    (when (and (= :other (:type eq-tok)) (= "=" (:text eq-tok)))
      (when-let [[_ k-tok] (prev-non-ws tokens eq-idx)]
        (and (= :ident (:type k-tok)) (= "follows" (:text k-tok)))))))

(defn- attr-key-string?
  "Whether the string token at `idx` is an attribute name (followed by `.`
  or `=` or preceded by `.`)."
  [tokens idx]
  (let [[_ p] (prev-non-ws tokens idx)
        [_ nx] (next-non-ws tokens idx)]
    (or (and p (= :other (:type p)) (= "." (:text p)))
        (and nx (= :other (:type nx)) (#{"." "="} (:text nx))))))

(defn- rewrite-string-token [tokens idx text rewrites input-names]
  (let [;; First rewrite URLs for any renamed repository.
        text (reduce (fn [s {:keys [renamed-from repository]}]
                       (rewrite-url-in-string s renamed-from repository))
                     text
                     rewrites)
        inner (when (and (>= (count text) 2) (str/starts-with? text "\"") (str/ends-with? text "\""))
                (subs text 1 (dec (count text))))]
    (cond
      (nil? inner) text
      (and (seq input-names) (contains? input-names inner) (attr-key-string? tokens idx))
      (str "\"" (get input-names inner) "\"")
      (and (seq input-names) (follows-value? tokens idx))
      (str "\"" (rewrite-follows-path inner input-names) "\"")
      :else text)))

(defn rewrite-flake-nix
  "Rewrites `flake-nix-text` according to `rewrites`, a sequence of
  `{:renamed-from :repository :input-names}` maps from `plan/rewrite`."
  [flake-nix-text rewrites]
  (if (empty? rewrites)
    flake-nix-text
    (let [input-names (apply merge (map :input-names rewrites))
          tokens (tokenize flake-nix-text)]
      (apply str
             (map-indexed
              (fn [idx {:keys [type text]}]
                (case type
                  :string (rewrite-string-token tokens idx text rewrites input-names)
                  :ident (get input-names text text)
                  text))
              tokens)))))
