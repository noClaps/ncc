// Arrays filled in loops, indexed in and out of what the fill covers
fn fill(int n, int m) int[] {
  mut int[] a = []
  mut int i = 0
  while i < n {
    a = a <> [i * 3]
    i = i + 1
  }
  mut int s = 0
  mut int j = 0
  while j < m {
    s = s + a[j]
    j = j + 1
  }
  return a <> [s]
}
fn shrink(int n) int {
  mut int[] a = [1, 2, 3, 4, 5, 6, 7, 8]
  mut int i = 0
  while i < n {
    a = a[1:$]
    i = i + 1
  }
  return a[n]
}
int n = @as(int, @args().len)
@println(fill(n + 4, n + 4))
@println(shrink(n + 1))
