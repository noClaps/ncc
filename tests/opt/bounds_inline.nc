// Array bounds, negative index and `$` checks are written out inline in release builds.
// expect-c: nc_panic("index out of bounds"
// expect-c: nc_panic("negative index"
// expect-c: nc_arr_unique(
// reject-c: nc_arr_at(
// reject-c: nc_arr_slot(
// reject-c: nc_index(
// reject-c: nc_dollar(
str[] argv = @args()
int n = @as(int, argv.len) - 2
mut int[] xs = [10, 20, 30]
xs[n] = 5
xs[$] = xs[$ - argv.len] + 1
@println(xs[n + 1])
@println(xs)
