; Outline for VCD files: the module hierarchy ($scope ... $upscope). $scope
; blocks nest in the grammar, so Zed shows the real hierarchy in the outline
; panel and breadcrumbs. Signals are left out: designs can have 100k+ of them.

(scope
  type: (scope_type) @context
  name: (scope_name) @name) @item
