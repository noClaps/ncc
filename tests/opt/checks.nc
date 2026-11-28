// Range analysis: in-bounds indexing and counters that cannot overflow are unchecked, but the
// running sum, which can overflow, is still checked.
// reject-c: nc_arr_at
// reject-c: nc_index
// reject-c: nc_u64_to_i64
// reject-c: > (uint64_t)INT64_MAX
// expect-count: 1 ckd_add(
str[] args = @args()
int[] xs = [1, 2, @as(int, args.len)]
mut int s = 0
for i in xs {
  s = s + xs[i]
}
mut int j = 0
while j < @as(int, xs.len) {
  j = j + 1
}
@println("{s} {j}")
