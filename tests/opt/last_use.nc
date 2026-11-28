// A local at its last use hands its reference on instead of retaining it and releasing it at
// the end of its scope: a row pushed onto a table, an array copied to be changed, a returned
// value. One that is used again keeps its own reference.
// expect-count: 1 = rt_
// expect-c: ->len++] = v
fn table(int n) int[][] {
  mut int[][] g = []
  mut int i = 0
  while i < n {
    mut int[] row = [i]
    row[0] = row[0] * 2
    g = g <> [row]
    i = i + 1
  }
  return g
}
fn twice(int[] xs) int[][] {
  int[] a = [xs[0], 1]
  mut int[] b = a
  b[0] = 5
  int[] c = b
  return [a, c, c]
}
int n = @as(int, @args().len)
@println(table(n + 2), " ", twice([n]))
