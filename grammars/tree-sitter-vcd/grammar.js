// SPDX-License-Identifier: MIT
// Copyright (c) 2026 surfer-zed contributors
//
// tree-sitter grammar for VCD (Value Change Dump) files, as defined by
// IEEE 1364 section 18 and IEEE 1800 section 21.7, including the common
// extensions emitted by real tools (string changes, $attrbegin/$attrend,
// unknown $commands, VHDL scope/var types).
//
// Design goals: flat and fast. VCD files can be hundreds of MB, so value
// changes are small nodes made of a few regex tokens, there is no external
// scanner, and the only nesting is $scope blocks.
//
// Lexing notes:
//   * Identifier codes are runs of printable ASCII (33..126), so `$` and `#`
//     can be part of one. Every value change (`0!`, `1#`, `b0101 $`,
//     `r1.5 #`, `sfoo !`) is lexed as a single token, which keeps the tree
//     tiny for huge files and makes `0$` / `1#` unambiguous.
//   * Free text ($comment/$date/$version/unknown commands) is split into
//     whitespace-separated words; a word is anything except exactly `$end`.

/* eslint-disable arrow-parens */
/* global grammar, choice, seq, repeat, optional, token */

module.exports = grammar({
  name: 'vcd',

  // Whitespace (including newlines) is insignificant everywhere.
  extras: _ => [/\s+/],

  rules: {
    source_file: $ => repeat($._item),

    _item: $ => choice(
      $.scope,
      $.var_declaration,
      $.timescale_declaration,
      $.comment_command,
      $.date_command,
      $.version_command,
      $.enddefinitions_command,
      $.dump_command,
      $.generic_command,
      $.timestamp,
      $._change,
      $.end_command,
    ),

    // ---- Declaration commands -------------------------------------------

    // `$scope <type> <name> $end` ... `$upscope $end`. Scopes nest, which
    // gives the editor a real hierarchy for the outline and breadcrumbs.
    scope: $ => seq(
      '$scope',
      field('type', $.scope_type),
      // Some writers emit an empty name (`$scope module  $end`).
      optional(field('name', $.scope_name)),
      '$end',
      repeat($._item),
      '$upscope',
      '$end',
    ),

    scope_type: _ => /[A-Za-z_][A-Za-z0-9_]*/,
    scope_name: _ => /\S+/,

    // `$var <type> <size> <id> <reference> [bit-select] $end`
    var_declaration: $ => seq(
      '$var',
      field('type', $.var_type),
      field('size', $.size),
      field('id', $.identifier_code),
      field('reference', $.reference),
      repeat($.bit_select),
      '$end',
    ),

    var_type: _ => /[A-Za-z_][A-Za-z0-9_]*/,
    size: _ => /[0-9]+/,
    // Reference names may contain brackets (`mem[3][7:0]`), dots, escapes...
    reference: _ => /\S+/,
    // A separate bit-select such as `[7:0]` or `[3]`.
    bit_select: _ => /\[[^\]\s]*\]/,

    // `$timescale 1ns $end` or `$timescale 1 ns $end`
    timescale_declaration: $ => seq(
      '$timescale',
      optional($.timescale_number),
      optional($.timescale_unit),
      '$end',
    ),
    timescale_number: _ => /[0-9]+/,
    timescale_unit: _ => /[A-Za-z]+/,

    comment_command: $ => seq('$comment', repeat($.text), '$end'),
    date_command: $ => seq('$date', repeat($.text), '$end'),
    version_command: $ => seq('$version', repeat($.text), '$end'),

    enddefinitions_command: _ => seq('$enddefinitions', '$end'),

    // Any other `$name ... $end` command ($attrbegin, $attrend, vendor
    // extensions). Known commands above win the tie against this regex
    // because string tokens take precedence over regexes of equal length.
    generic_command: $ => seq($.command_name, repeat($.text), '$end'),
    command_name: _ => /\$[A-Za-z_][A-Za-z0-9_]*/,

    // A word of free text: any non-space run that is not exactly `$end`.
    text: _ => token(choice(
      /[^\s$]\S*/,
      /\$([^\se]\S*)?/,
      /\$e([^\sn]\S*)?/,
      /\$en([^\sd]\S*)?/,
      /\$end\S+/,
    )),

    // ---- Simulation commands --------------------------------------------

    // `$dumpvars`, `$dumpall`, `$dumpon`, `$dumpoff` are kept flat: the
    // value changes that follow are ordinary items and the closing `$end`
    // is a separate `end_command`. This is deliberate: several real writers
    // omit the `$end` after `$dumpvars`, and a flat layout keeps the tree
    // shallow for huge files.
    dump_command: _ => choice('$dumpvars', '$dumpall', '$dumpon', '$dumpoff'),

    // The `$end` closing a dump block (or any stray `$end`).
    end_command: _ => '$end',

    // `#<decimal time>` as a single token (no `#` can start an identifier
    // code in the position where a timestamp is valid).
    timestamp: _ => /#[0-9]+/,

    _change: $ => choice(
      $.scalar_change,
      $.vector_change,
      $.real_change,
      $.string_change,
    ),

    // Each value change is ONE token (one small leaf node), which keeps the
    // tree compact for huge files. The identifier code is the last
    // whitespace-free run of printable ASCII (33..126) on the change, so it
    // may contain `$` or `#`.

    // `0!`  `1#`  `x$`  `Z"` -- value immediately followed by identifier code.
    scalar_change: _ => token(/[01xXzZuUwWlLhH-][!-~]+/),

    // `b0101 !`  `bxxzz #`
    vector_change: _ => token(/[bB][01xXzZuUwWlLhH-]+[ \t]+[!-~]+/),

    // `r3.14 "`  `r-1e-3 "`  `rinf "`  `rnan "`
    real_change: _ => token(/[rR][-+.0-9A-Za-z]+[ \t]+[!-~]+/),

    // `sfoo\040bar !` (spaces are escaped by the writer)
    string_change: _ => token(/s\S*[ \t]+[!-~]+/),

    // One or more printable ASCII characters 33..126.
    identifier_code: _ => /[!-~]+/,
  },
});
