// expect-exit: 101
// expect-stderr: panic: index out of bounds (tests/panic/fill_len.nc:14)
// An array filled in a loop is as long as its counter, and no longer.
fn fill(int n, int m) int {
  mut int[] a = []
  mut int i = 0
  while i < n {
    a = a <> [i]
    i = i + 1
  }
  mut int s = 0
  mut int j = 0
  while j < m {
    s = s + a[j]
    j = j + 1
  }
  return s
}
int n = @as(int, @args().len)
@println(fill(n + 2, n + 3))
