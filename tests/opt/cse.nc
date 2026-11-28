// Common subexpressions are computed once.
// expect-count: 1 ckd_add(
// expect-count: 1 ckd_mul(
int x = @as(int, @args().len)
int y = x - 7
int a = (x + y) * (x + y)
@println(a)
@println(x + y)
