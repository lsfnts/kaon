(comment) @comment
(string) @string
(number) @number
(bool) @boolean

[
  "if" "elif" "else" "endif"
  "foreach" "endforeach"
  "break" "continue"
  "and" "or" "not" "in"
] @keyword

(normal_command
  command: (identifier) @function.builtin
  (#match? @function.builtin "^(project|executable|library|static_library|shared_library|both_libraries|custom_target|generator|dependency|declare_dependency|subdir|subproject|test|benchmark|add_test_setup|add_project_arguments|add_project_dependencies|include_directories|configure_file|option|get_option|import|find_program|summary|message|warning|error|files)$"))

(keyword_item key: (identifier) @property)
(identifier) @variable
