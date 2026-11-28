// Range analysis: in-bounds indexing and counters that cannot overflow are unchecked, but the
// running sum, which can overflow, is still checked.
// reject-c: nc_arr_at
// reject-c: nc_index
// reject-c: nc_u64_to_i64
// expect-count: 1 nc_add_i64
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
