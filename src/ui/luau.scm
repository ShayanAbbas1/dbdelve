(comment) @comment
(hash_bang_line) @comment
[
  "and" "do" "else" "elseif" "end" "export" "for" "function" "if" "in"
  "local" "not" "or" "repeat" "return" "then" "type" "typeof" "until" "while"
  (break_statement) (continue_statement)
] @keyword

(function_call name: (identifier) @function)
(function_declaration name: (identifier) @function)
(function_call name: (dot_index_expression field: (identifier) @function))
(function_declaration name: (dot_index_expression field: (identifier) @function))
(method_index_expression method: (identifier) @function)
(field name: (identifier) @property)
(dot_index_expression field: (identifier) @property)
(builtin_type) @type
(type/identifier) @type
(generic_type (identifier) @type)
(identifier) @variable

(number) @number
[(true) (false)] @boolean
(nil) @constant
(string) @string
(escape_sequence) @string.escape
["(" ")" "[" "]" "{" "}"] @punctuation.bracket
["," "." ":" ";"] @punctuation.delimiter
[
  "+" "-" "*" "/" "//" "%" "^" "#" ".." "=" "==" "~=" "<" ">" "<=" ">="
  "+=" "-=" "*=" "/=" "//=" "%=" "^=" "..=" "&" "|" "?" "::" "->"
] @operator
