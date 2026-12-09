// expect: Array size `N - 1` evaluates to -1, which is not a valid size.
fn rest<type T, uint N>(T[N] _a) T[N - 1] { return [] }
int[0] x = []
_ = rest<int, 0>(x)
