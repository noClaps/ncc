# tree-sitter-nc

A minimal structural [tree-sitter](https://tree-sitter.github.io/) grammar for the NC
programming language.

## Design

Syntax and semantic highlighting are handled by `ncc lsp` via LSP semantic tokens
([`src/lsp/hints.rs`](../../src/lsp/hints.rs)). This grammar intentionally keeps only
what editors require synchronously from a parse tree:

- comments, chars, and single-line / multiline strings (including escapes and
  interpolations) for string/comment scope detection and safe nesting;
- balanced `{ }`, `( )` and `[ ]` groups for bracket matching and indentation;
- declaration skeletons (`fn`, `struct`, `enum`, `type`, `extern`, `test`) for outlines,
  tags and runnable tests.

## Development

```bash
tree-sitter generate   # regenerate src/ from grammar.js
tree-sitter test       # corpus tests (test/corpus) and highlight tests (test/highlight)
tree-sitter parse file.nc
```

Queries: `queries/highlights.scm` and `queries/tags.scm`.
