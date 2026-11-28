// An operation whose check range analysis dropped cannot panic where it is, so the invariant
// code of a loop condition after it is still computed once, before the loop.
// expect-order: _cse = (v ;; for (;;)
// expect-count: 1  - v
fn pairs(uint n, uint i) uint {
  mut uint c = 0
  if {
    i < n -> {
      mut uint j = 0
      while j + 1 < n - i and j < 1000 {
        c = c + 1
        j = j + 1
      }
    }
    _ -> {}
  }
  return c
}
uint u = @args().len
@println(pairs(u + 5, u))
