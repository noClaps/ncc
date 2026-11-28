// A struct local assigned a literal as a whole is split too: each field is stored once all
// fields are evaluated, through a temporary when a later field reads it (a swap).
// reject-c: nc_P v
// reject-c: nc_P t
// expect-count: 1 _new = v
struct P {
  int x
  int y
}
fn add(P a, P b) P {
  return P{.x = a.x + b.x, .y = a.y + b.y}
}
int n = @as(int, @args().len)
mut P acc = P{.x = 0, .y = 0}
mut int i = 0
while i < n * 10 {
  acc = add(acc, P{.x = 1, .y = i})
  acc = P{.x = acc.y, .y = acc.x}
  i = i + 1
}
@println(acc.x, " ", acc.y)
