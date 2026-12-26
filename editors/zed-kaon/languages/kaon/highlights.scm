; Where several patterns fit, the last one counts.
(identifier) @variable
(comment) @comment
(number) @number
(bool) @boolean
(string) @string
(escape_sequence) @string.escape

[
  "if" "elif" "else" "endif"
  "foreach" "endforeach" "in"
  "and" "or" "not"
  (keyword_break)
  (keyword_continue)
] @keyword

["=" "==" "!=" "+" "+=" "-=" "/" "/=" "<" ">" ">=" "?"] @operator
["(" ")" "[" "]" "{" "}"] @punctuation.bracket
["," "." ":"] @punctuation.delimiter

(normal_command command: (identifier) @function)
(pair key: (identifier) @property)

((identifier) @variable.special
  (#match? @variable.special "^(kaon|meson|build_machine|host_machine|target_machine)$"))
