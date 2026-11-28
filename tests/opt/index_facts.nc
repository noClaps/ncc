// An index that passed its bounds check stays in bounds until the index or the array changes:
// `xs[j]` and `xs[j + 1]` are checked once each, then read and stored without checks, and
// `j + 1` cannot overflow once it was below a length.
// expect-count: 2 nc_panic("index out of bounds"
// expect-count: 0 ckd_add(&ov
fn swap_up(int[] input, uint j) int[] {
  mut int[] xs = input
  if {
    xs[j] > xs[j + 1] -> {
      int t = xs[j]
      xs[j] = xs[j + 1]
      xs[j + 1] = t
    }
    _ -> {}
  }
  return xs
}
uint n = @args().len
@println(swap_up([3, 2, 1], n - 1))
