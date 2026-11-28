// An array a statement stored into stays unique through the statements after it that cannot
// share it, so only the first of a run of stores checks the reference count; a statement that
// reads the array whole may share it, and the store after it checks again.
// expect-count: 3 nc_arr_unique(&
fn swap(int[] input, uint i, uint j) int[] {
  mut int[] xs = input
  int t = xs[i]
  xs[i] = xs[j]
  xs[j] = t
  xs = xs <> [t]
  return xs
}
fn share(int[] input, int k) int[][] {
  mut int[] xs = input
  xs[0] = k
  int[] keep = xs
  xs[1] = k
  return [keep, xs]
}
uint n = @args().len
@println(swap([1, 2, 3], n - 1, n), " ", share([5, 6], @as(int, n)))
