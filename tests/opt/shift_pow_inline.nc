// Shifts and integer powers check inline in release builds; a constant exponent is unrolled.
// expect-c: ckd_mul(
// expect-c: nc_panic("shift amount out of range"
// expect-c: nc_panic("negative exponent"
// reject-c: nc_shl_i64(
// reject-c: nc_shr_i64(
// reject-c: nc_pow_i64(
// reject-c: nc_pow_u64(
// expect-count: 1 while (
int one = @as(int, @args().len)
int k = one * 3
@println(one << k)
@println((0 - 40 * one) >> k)
@println((k + 2) ** 3)
@println(k ** (k + 10))
@println(@as(uint, k) ** 5)
