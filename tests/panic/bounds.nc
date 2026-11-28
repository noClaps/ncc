// expect-exit: 101
// expect-stderr: panic: index out of bounds (tests/panic/bounds.nc:9)
// Indexing that range analysis cannot prove in bounds keeps its check.
int n = @as(int, @args().len)
int[] xs = [1, 2, 3]
mut int s = 0
mut int i = 0
while i <= n + 2 {
  s = s + xs[i]
  i = i + 1
}
@println(s)
