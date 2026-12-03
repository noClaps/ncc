/**
 * @file Minimal structural Tree-sitter grammar for NC.
 *
 * Syntax and semantic highlighting are provided by `ncc lsp` (semantic tokens).
 * This grammar keeps only what editors need synchronously from a parse tree:
 * - comments, strings (with escapes and interpolations) and chars (for bracket
 *   auto-closing `not_in`, matching and nesting);
 * - balanced `{ }`, `( )` and `[ ]` groups (for brackets and indentation);
 * - declaration skeletons (for outline, breadcrumbs, tags and runnable tests).
 */

/// <reference types="tree-sitter-cli/dsl" />
// @ts-check

module.exports = grammar({
  name: 'nc',

  word: ($) => $.identifier,

  extras: ($) => [$.comment, /\s/],

  conflicts: ($) => [
    // `pub` before a declaration vs `pub` before a variable (`pub int x = 1`)
    [$.visibility, $._token],
    // `fn name(...)` declaration vs `fn name = fn(...)` function variable
    [$.function_declaration, $._token],
  ],

  rules: {
    source_file: ($) => repeat($._item),

    _item: ($) =>
      choice(
        $.struct_declaration,
        $.enum_declaration,
        $.type_declaration,
        $.extern_declaration,
        $.function_declaration,
        $.test_declaration,
        $._token,
      ),

    visibility: (_) => prec.dynamic(1, 'pub'),

    // ------------------------------------------------------------------ declarations

    struct_declaration: ($) =>
      seq(
        optional($.visibility),
        'struct',
        field('name', $.identifier),
        optional($.angles),
        '{',
        repeat(seq($.field_declaration, optional(','))),
        '}',
      ),

    field_declaration: ($) => seq($._type, field('name', $.identifier)),

    enum_declaration: ($) =>
      seq(
        optional($.visibility),
        'enum',
        field('name', $.identifier),
        optional($.angles),
        '{',
        repeat(seq($.enum_member, optional(','))),
        '}',
      ),

    enum_member: ($) => seq(field('name', $.identifier), optional($.parens)),

    type_declaration: ($) =>
      seq(optional($.visibility), 'type', field('name', $.identifier), '=', $._type),

    extern_declaration: ($) =>
      seq(
        'extern',
        field('path', $.string),
        'as',
        field('alias', $.identifier),
        '{',
        repeat($.extern_function),
        '}',
      ),

    extern_function: ($) =>
      seq(
        'fn',
        field('name', $.identifier),
        $.parens,
        optional(choice($._type, '!')),
        '=',
        field('symbol', $.string),
      ),

    function_declaration: ($) =>
      prec.dynamic(1, seq(
        optional($.visibility),
        'fn',
        field('name', $.identifier),
        optional($.angles),
        $.parens,
        optional(choice($._type, '!')),
        field('body', $.block),
      )),

    test_declaration: ($) => seq('test', field('name', $.string), field('body', $.block)),

    // ------------------------------------------------------------------ structural groups

    block: ($) => seq('{', repeat(choice($.function_declaration, $._token)), '}'),
    parens: ($) => seq('(', repeat($._token), ')'),
    brackets: ($) => seq('[', repeat($._token), ']'),
    angles: ($) => seq('<', repeat(choice($.angles, $.parens, $.brackets, $._angle_atom)), '>'),

    // Coarse type shape used only to locate field names and declaration boundaries.
    _type: ($) =>
      seq(
        repeat(choice('fut', $.brackets)),
        choice(
          seq(
            $.identifier,
            repeat(seq(token.immediate('.'), $.identifier)),
            optional(alias($._immediate_angles, $.angles)),
          ),
          $.parens,
        ),
        repeat(choice(alias($._immediate_brackets, $.brackets), token.immediate('?'), token.immediate('!'))),
      ),

    _immediate_brackets: ($) => seq(token.immediate('['), repeat($._token), ']'),
    _immediate_angles: ($) =>
      seq(token.immediate('<'), repeat(choice($.angles, $.parens, $.brackets, $._angle_atom)), '>'),

    _token: ($) =>
      choice(
        $.block,
        $.parens,
        $.brackets,
        $.string,
        $.multiline_string,
        $.char,
        $.identifier,
        '<',
        '>',
        'pub',
        'fn',
        'fut',
        'as',
        '.',
        ',',
        '=',
        '?',
        '!',
        $._atom,
      ),

    _angle_atom: ($) =>
      choice(
        $.identifier,
        $.string,
        $.multiline_string,
        $.char,
        'type',
        'fut',
        'fn',
        '.',
        ',',
        '=',
        '?',
        '!',
        $._atom,
      ),

    // ------------------------------------------------------------------ lexical

    identifier: (_) => /[A-Za-z_][A-Za-z0-9_]*/,

    _atom: (_) => choice(/[0-9][0-9A-Za-z_]*/, '/', /[^A-Za-z0-9_\s()\[\]{}<>"'\/.,=?!]/),

    escape_sequence: (_) => token.immediate(choice(/\\[nrte\\'"{]/, /\\u\{[0-9a-fA-F]{1,6}\}/)),

    char: ($) => seq("'", choice($.escape_sequence, token.immediate(/[^'\\\n]/)), token.immediate("'")),

    string: ($) =>
      seq(
        '"',
        repeat(choice(
          alias(token.immediate(prec(1, /[^"\\{\n]+/)), $.string_content),
          $.escape_sequence,
          $.interpolation,
        )),
        token.immediate('"'),
      ),

    multiline_string: ($) =>
      seq(
        '"""',
        repeat(choice(
          alias(token.immediate(prec(1, /([^"\\{]|"[^"\\{]|""[^"\\{])+/)), $.string_content),
          $.escape_sequence,
          $.interpolation,
        )),
        token.immediate('"""'),
      ),

    interpolation: ($) => seq(token.immediate('{'), repeat($._token), '}'),

    comment: (_) => token(seq('//', /[^\n]*/)),
  },
});
