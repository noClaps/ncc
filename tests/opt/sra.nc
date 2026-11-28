// Struct and tuple locals built from literals and used only by field become a local per
// field, nested ones included; one read whole stays a struct.
// expect-c: v_x = g
// reject-c: nc_Seg
// expect-count: 1 nc_V v
struct V {
  int x
  int y
}
struct Seg {
  V a
  V b
}
fn dot(V p, V q) int {
  return p.x * q.x + p.y * q.y
}
fn len(Seg s) int {
  return dot(s.a, s.b)
}
fn keep(V v) V {
  return v
}
int n = @as(int, @args().len)
mut int total = 0
mut int i = 0
while i < n {
  mut V v = V{.x = i, .y = n}
  v.x = v.x + 1
  total = total + len(Seg{.a = v, .b = V{.x = 2, .y = i}})
  (int, int) t = (i, n)
  total = total + t[0] * t[1]
  i = i + 1
}
V w = keep(V{.x = n, .y = 1})
@println(total, " ", w.x)
