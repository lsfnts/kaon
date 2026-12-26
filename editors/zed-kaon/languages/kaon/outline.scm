((normal_command
  command: (identifier) @context
  .
  (variableunit (string) @name)) @item
  (#match? @context "^(project|executable|library|static_library|shared_library|shared_module|both_libraries|custom_target|test|benchmark|subdir|subproject|option)$"))
