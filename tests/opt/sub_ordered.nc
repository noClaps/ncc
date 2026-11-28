// `x - y` cannot overflow where `y < x` is known, nor for an `int` `y` not negative with `y <= x`.
// reject-c: ckd_sub(
fn gap(uint n, uint i) uint {
  return if {
    i < n -> { break n - i }
    _ -> { break 0 }
  }
}
fn back(int n, int i) int {
  return if {
    0 <= i and i < n -> { break n - i }
    _ -> { break 0 }
  }
}
uint u = @args().len
@println(gap(u + 3, u), " ", back(@as(int, u) + 5, 2))
