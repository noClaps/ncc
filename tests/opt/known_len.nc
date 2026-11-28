// An index below the length a mutable array is known to have, from its literal and the pushes
// since, is in bounds.
// reject-c: out of bounds
fn build(int k) int[] {
  mut int[] xs = [k, k + 1]
  xs[0] = xs[1] * 2
  xs = xs <> [k]
  xs[2] = xs[0] + xs[2]
  return xs
}
@println(build(@as(int, @args().len)))
