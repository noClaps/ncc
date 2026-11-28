// Loop-invariant code is computed once, before the loop.
// expect-order: ckd_mul( ;; for (;;)
// expect-order: / INT64_C(3) ;; for (;;)
// expect-count: 1 ckd_mul(
int n = @as(int, @args().len)
int k = n + 5
mut int s = 0
mut int i = 0
while i < n * k {
  s = s + k / 3
  i = i + 1
}
@println(s)
