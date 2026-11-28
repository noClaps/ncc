// expect-exit: 101
// expect-stderr: panic: integer overflow (tests/panic/min_div.nc:6)
// The smallest `int` divided by -1 overflows; modulo -1 is 0.
int min = -9223372036854775807 - @as(int, @args().len)
@println(min % (0 - @as(int, @args().len)))
@println(min / (0 - @as(int, @args().len)))
