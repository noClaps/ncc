// Every call of a non-recursive function is inlined, and the blocks inlining leaves are
// flattened: no function but `main` is left, and no result variables.
// reject-c: _sq(
// reject-c: _sum(
// reject-c: int64_t res
// reject-c: goto
fn sq(int x) int {
  return x * x
}
fn sum(int n) int {
  mut int s = 0
  mut int i = 0
  while i < n {
    s = s + sq(i)
    i = i + 1
  }
  return s
}
@println(sum(@as(int, @args().len)))
