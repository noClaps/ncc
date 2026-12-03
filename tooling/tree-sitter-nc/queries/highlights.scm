; Syntax and semantic highlighting are provided by `ncc lsp` (semantic tokens).
; Only comments and string/char literals are captured here, so editors can detect
; string/comment scopes (e.g. Zed's `not_in = ["string", "comment"]`) synchronously.

(char) @character
(string) @string
(multiline_string) @string
(escape_sequence) @string.escape

(interpolation
  "{" @punctuation.special
  "}" @punctuation.special)

(comment) @comment
((comment) @comment.documentation
  (#match? @comment.documentation "^///"))
