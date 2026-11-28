// expect-exit: 101
// expect-stderr: panic: `$` used on an empty sequence (tests/panic/dollar_empty.nc:11)
// `$` of an empty array has no last index.
str[] argv = @args()
mut int[] xs = []
mut uint i = 1
while i < argv.len {
  xs = xs <> [1]
  i = i + 1
}
@println(xs[$])
