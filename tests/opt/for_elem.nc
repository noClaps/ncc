// The element a `for` loop iterates, read again in its body, is bound to a local before the
// loop: `g[r][c]` reads the borrowed row, in bounds, without checking or retaining it.
// reject-c: out of bounds
// reject-c: = rt_
fn total(int[][] g) int {
  mut int s = 0
  for r in g {
    for c in g[r] {
      s = s + g[r][c] * @as(int, c)
    }
  }
  return s
}
int n = @as(int, @args().len)
@println(total([[n, 2], [3, 4, n]]))
