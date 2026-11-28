// Indices below `@as(int, a.len)`, or a `uint` counter below `a.len` used through `@as`,
// are in bounds; one known not to be negative is checked only against the length, element
// stores included.
// reject-c: nc_panic("negative index"
// expect-count: 1 nc_panic("index out of bounds"
fn total(int[] p) int {
  mut int c = 0
  mut int j = 0
  while j < @as(int, p.len) {
    c = c + p[j]
    j = j + 1
  }
  return c
}
fn total_u(int[] p) int {
  mut int c = 0
  mut uint j = 0
  while j < p.len {
    c = c + p[@as(int, j)]
    j = j + 1
  }
  return c
}
fn clear(bool[] q) bool[] {
  mut bool[] p = q
  mut int k = 0
  while k < @as(int, p.len) {
    p[k] = false
    k = k + 2
  }
  return p
}
fn mk(int n) int[] {
  mut int[] r = []
  mut int i = 0
  while i < n {
    r = r <> [i]
    i = i + 1
  }
  return r
}
int[] a = mk(@as(int, @args().len) + 3)
@println(total(a), " ", total_u(a), " ", clear([a.len > 3, true, true]))
@println(a[@as(int, @args().len)])
