(ns nix-flake-bump-cascade.template
  "The plan's templates: text with `{field}` placeholders, `{{` and `}}`
  standing for literal braces.")

(defn- field-name-char? [c]
  (or (Character/isLetterOrDigit (char c)) (= \- c) (= \_ c)))

(defn- with-literal [segments literal]
  (if (empty? literal) segments (conj segments literal)))

(defn parse
  "Parses `text` into a vector of segments, each a string or
  `{:field name}`, or returns `{:error message}`."
  [^String text]
  (loop [i 0, literal "", segments []]
    (if (>= i (count text))
      (with-literal segments literal)
      (let [c (.charAt text i)
            next-c (when (< (inc i) (count text)) (.charAt text (inc i)))]
        (cond
          (and (= \{ c) (= \{ next-c)) (recur (+ i 2) (str literal \{) segments)
          (and (= \} c) (= \} next-c)) (recur (+ i 2) (str literal \}) segments)
          (= \} c) {:error (str "its \"}\" at offset " i " closes no field; \"}}\" is a literal \"}\"")}
          (= \{ c)
          (let [end (.indexOf text "}" (int (inc i)))
                field (when (pos? end) (subs text (inc i) end))]
            (cond
              (neg? end)
              {:error (str "its field at offset " i " has no \"}\"; \"{{\" is a literal \"{\"")}
              (or (empty? field) (not (every? field-name-char? field)))
              {:error (str "its field at offset " i ", " (pr-str field) ", isn't a name")}
              :else (recur (inc end) "" (conj (with-literal segments literal) {:field field}))))
          :else (recur (inc i) (str literal c) segments))))))

(defn fields
  "The field names a parsed template uses, in order of first use."
  [segments]
  (into [] (comp (keep :field) (distinct)) segments))

(defn render
  "Fills a parsed template's fields from `values`, a map from field name to
  string."
  [segments values]
  (apply str (map #(if (map? %) (get values (:field %)) %) segments)))
