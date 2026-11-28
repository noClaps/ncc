// expect-exit: 101
// expect-stderr: panic: negative index (tests/panic/negative_index.nc:6)
// A negative index panics before the bounds are looked at.
int[] xs = [1, 2, 3]
int i = @as(int, @args().len) - 2
@println(xs[i])
