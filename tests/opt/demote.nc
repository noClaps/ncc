// Top-level variables that no function uses become locals of `main`, so they are split into
// fields and appended to without copies; one a function uses stays a global.
// expect-c: int64_t v
// expect-c: g0_used
// reject-c: nc_P g
// reject-c: nc_arr * g
struct P {
  int x
  int y
}
mut int used = 0
// recursive, so it stays a call
fn bump(int k) {
  if {
    k > 0 -> { bump(k - 1) }
    _ -> { used = used + 1 }
  }
}
int n = @as(int, @args().len)
mut P p = P{.x = n, .y = 2}
mut int[] a = []
mut int i = 0
while i < n {
  p.x = p.x + p.y
  a = a <> [p.x]
  bump(i)
  i = i + 1
}
@println(p.x, " ", a, " ", used)
