// expect-exit: 101
// expect-stderr: panic: negative value cannot be converted to uint (tests/panic/conversion.nc:5)
// An inline conversion check panics with the runtime helper's message.
int n = @as(int, @args().len) - 2
@println(@as(uint, n))
