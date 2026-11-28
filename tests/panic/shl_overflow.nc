// expect-exit: 101
// expect-stderr: panic: integer overflow (tests/panic/shl_overflow.nc:5)
// Shifting set bits out of an int panics.
int one = @as(int, @args().len)
@println((one * 3) << 62)
