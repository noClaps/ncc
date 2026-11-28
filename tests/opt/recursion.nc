// Recursive functions stay functions; the non-recursive functions they call are inlined.
// expect-c: _fact(
// reject-c: _dec(
fn dec(int n) int {
  return n - 1
}
fn fact(int n) int {
  return if {
    n <= 1 -> { break 1 }
    _ -> { break n * fact(dec(n)) }
  }
}
@println(fact(@as(int, @args().len) + 4))
