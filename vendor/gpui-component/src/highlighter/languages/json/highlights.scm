(comment) @comment

; dbdelve patch: the first capture of a range wins over the generic string.
(pair key: (string) @property)

(string) @string
(escape_sequence) @string.escape

(number) @number

; dbdelve patch: distinguish booleans and null from numbers.
[
  (true)
  (false)
] @variant

(null) @keyword

[
  ","
  ":"
  "{"
  "}"
  "["
  "]"
] @punctuation
