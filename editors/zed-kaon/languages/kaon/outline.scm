(normal_command
  command: (identifier) @context
  (#match? @context "^(project|executable|library|static_library|shared_library|both_libraries|custom_target|test|benchmark|subdir|option)$")
  (string) @name) @item
