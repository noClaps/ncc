// A conversion that keeps every value in range (`int` to `float`, `byte` to `int`) cannot
// panic, so a loop that does not change its operand computes it once, before the loop.
// expect-order: = ((double)v ;; for (;;)
// expect-count: 1 (double)v
int n = @as(int, @args().len)
mut float t = 0.0
mut int i = 0
while i < 10 {
  t = t + @as(float, n) * 0.5
  i = i + 1
}
@println(t)
