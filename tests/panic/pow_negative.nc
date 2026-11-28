// expect-exit: 101
// expect-stderr: panic: negative exponent (tests/panic/pow_negative.nc:5)
// An int power with a negative exponent panics.
int one = @as(int, @args().len)
@println(one ** (0 - one))
