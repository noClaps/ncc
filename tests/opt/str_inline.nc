// String indexing and stores, and array and string slices, check their bounds inline in
// release builds and call the runtime only for the work itself.
// expect-c: nc_panic("string index out of bounds"
// expect-c: nc_panic("slice out of bounds"
// expect-c: nc_str_at_u(
// expect-c: nc_str_set_u(
// expect-c: nc_str_slice_u(
// expect-c: nc_arr_slice_u(
// reject-c: nc_str_at(
// reject-c: nc_str_set(
// reject-c: nc_str_slice(
// reject-c: nc_arr_slice(
// reject-c: if (0 < 0)
str[] argv = @args()
uint n = argv.len
mut str s = "héllo wörld"
@println(s[n])
s[n] = 'E'
@println(s[0:n + 3])
int[] xs = [1, 2, 3, 4]
@println(xs[n:$ - n])
