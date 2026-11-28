// expect-exit: 101
// expect-stderr: panic: integer overflow (tests/panic/pow_overflow.nc:5)
// A power past int's range panics.
int one = @as(int, @args().len)
@println((one + 1) ** 63)
