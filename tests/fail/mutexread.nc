// expect: `x` is a `mutex` and cannot be accessed directly.
mutex int x = 1
int y = x + 1
