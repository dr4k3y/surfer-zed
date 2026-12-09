; Highlights for VCD (Value Change Dump) files.
; Grammar: grammars/tree-sitter-vcd (MIT).

; Commands: $scope, $upscope, $var, $timescale, $enddefinitions, $dump*, $end
[
  "$scope"
  "$upscope"
  "$var"
  "$timescale"
  "$comment"
  "$date"
  "$version"
  "$enddefinitions"
  "$end"
  (dump_command)
  (end_command)
] @keyword

; Vendor / unknown commands, e.g. $attrbegin
(command_name) @keyword

; Free text of $comment / $date / $version
(comment_command (text) @comment)
(date_command (text) @string)
(version_command (text) @string)
(generic_command (text) @string)

; Scope and variable types (module, task, wire, reg, real, ...)
(scope_type) @type
(var_type) @type

; Names
(scope_name) @function
(reference) @variable

; Numbers: bit widths, timescale, bit-selects, timestamps, vector/real values
(size) @number
(timescale_number) @number
(timescale_unit) @attribute
(bit_select) @number
(timestamp) @number

; Value changes are single tokens (value + identifier code), so each one gets
; a single colour. Identifier codes in $var declarations are labelled.
(scalar_change) @constant.builtin
(vector_change) @number
(real_change) @number
(string_change) @string
(identifier_code) @label
