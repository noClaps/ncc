// expect-exit: 101
// expect-stderr: panic: division by zero (tests/panic/hoisted.nc:9)
// A loop-invariant division moved out of the loop panics only after what ran before it.
int zero = @as(int, @args().len) - 1
mut int i = 0
@println("before")
while i < 3 {
  @println("iteration {i}")
  i = i + 10 / zero
}
