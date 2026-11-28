// Operations proven safe only under a condition stay under it: hoisting them out of a loop
// that does not run would divide by zero or read past the end of the array.
str[] argv = @args()
int zero = @as(int, argv.len) - 1
int[] empty = []
mut int i = 0
mut int s = 0
while i < zero {
  if {
    zero != 0 -> { s = s + 100 / zero }
    _ -> {}
  }
  i = i + 1
}
mut uint k = 0
mut int t = 0
while k < empty.len {
  t = t + empty[k]
  k = k + 1
}
@println("{s} {t}")
