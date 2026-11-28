// Common subexpressions are computed once.
// expect-count: 1 nc_add_i64
// expect-count: 1 nc_mul_i64
int x = @as(int, @args().len)
int y = x - 7
int a = (x + y) * (x + y)
@println(a)
@println(x + y)
