// expect-exit: 101
// expect-stderr: panic: shift amount out of range (tests/panic/shift_range.nc:5)
// A shift by the width or more panics.
int one = @as(int, @args().len)
@println(one << (one * 64))
