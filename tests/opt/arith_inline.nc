// Checked arithmetic and conversions are written out inline, without runtime helper calls.
// expect-c: ckd_add(
// expect-c: ckd_mul(
// expect-c: nc_panic("division by zero"
// expect-c: nc_panic("negative value cannot be converted to uint"
// reject-c: nc_add_i64(
// reject-c: nc_mul_i64(
// reject-c: nc_div_i64(
// reject-c: nc_i64_to_u64(
int n = @as(int, @args().len)
int m = n * n + n
int d = m / (n - 1)
@println(@as(uint, m - d))
