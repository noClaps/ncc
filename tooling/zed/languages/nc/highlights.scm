; Syntax and semantic highlighting are provided by `ncc lsp` (semantic tokens).
; Only comments and string/char literals are captured here so Zed's
; `not_in = ["string", "comment"]` bracket rules work synchronously.

(char) @string.special
(string) @string
(multiline_string) @string
(string_content) @string
(escape_sequence) @string.escape

(interpolation
  "{" @punctuation.special
  "}" @punctuation.special)

(comment) @comment
((comment) @comment.doc
  (#match? @comment.doc "^///"))
