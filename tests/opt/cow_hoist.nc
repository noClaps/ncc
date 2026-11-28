// A loop that stores into an array, and cannot share it, makes it unique once before the
// loop instead of on every store; one that shares it keeps the check on each store. A store
// into a variable needs no pointer to it.
// reject-c: *pp
// expect-order: nc_arr_unique(&v ;; for (uint64_t
// expect-count: 1     nc_arr_unique(&
fn fill(int n) int[] {
  mut int[] xs = [0, 0, 0, 0]
  for i in xs {
    xs[i] = n * @as(int, i)
  }
  return xs
}
fn share(int n) int[][] {
  mut int[] xs = [0, 0]
  mut int[][] out = []
  for i in xs {
    out = out <> [xs]
    xs[i] = n
  }
  return out
}
int n = @as(int, @args().len)
@println(fill(n), " ", share(n))
