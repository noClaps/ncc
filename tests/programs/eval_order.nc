// Operands are evaluated left to right: a later operand that changes a variable does not
// change the value already read from it.
mut int[] a = [5]
mut int g = 1
mut str s = "s"
fn grow() int[] {
  a = []
  return [1]
}
fn bump() int {
  g = g + 10
  return g
}
fn sets() str {
  s = "changed"
  return "!"
}
fn pair(int x, int y) int {
  return x * 100 + y
}
fn reset() int {
  a = [7, 8, 9]
  return 0
}
a = a <> grow()
@println(a)
@println(g + bump())
@println(pair(g, bump()))
int[] arr = [g, bump(), g]
@println(arr)
@println(s <> sets())
a = [1, 2]
@println(a[reset()])
a = [1, 2]
@println(a[reset():0])
mut int k = 1
@println(k + (if {
  k > 0 -> {
    k = 50
    break 1
  }
  _ -> { break 2 }
}))
