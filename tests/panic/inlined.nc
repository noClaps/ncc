// expect-exit: 101
// expect-stderr: panic: integer overflow (tests/panic/inlined.nc:6)
// An inlined function panics at its own line, as the call would.
int big = @as(int, @args().len) * 3037000500
fn square(int a) int {
  return a * a
}
@println(square(3))
@println(square(big))
