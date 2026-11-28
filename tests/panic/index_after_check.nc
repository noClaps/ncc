// expect-exit: 101
// expect-stderr: panic: index out of bounds (tests/panic/index_after_check.nc:8)
// An index that passed its check says nothing of a larger one.
int k = @as(int, @args().len) + 1
int[] xs = [1, 2, 3]
int a = xs[k]
@println(a)
@println(xs[k + 1] + a)
