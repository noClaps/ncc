// `x = x <> e` appends in place (interpolated text from its builder), and an array literal is
// pushed without being built.
// When `e` may change `x` (a call, with `x` a global), the copy is made instead.
// expect-c: nc_str_sb_into(
// expect-c: ->len++] = 
// expect-count: 1 nc_arr_cat(
// reject-c: nc_str_cat(
int n = @as(int, @args().len) + 3
mut int[] a = []
mut str s = ""
mut int i = 0
while i < n {
  a = a <> [i, i]
  s = s <> "{i},"
  i = i + 1
}
// recursive, so it stays a call, and it changes `a`, which stays a global
fn more(int k) int[] {
  return if {
    k <= 0 -> {
      a = a <> [k]
      break [k]
    }
    _ -> { break more(k - 1) }
  }
}
a = a <> more(n)
@println(a)
@println(s)
