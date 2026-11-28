// Widening stops a growing counter at the largest index first: a counter that indexes an array
// on every iteration stays below it, so `j + 1` in the loop condition cannot overflow.
// reject-c: ckd_add(
fn rises(int[] xs) uint {
  mut uint j = 0
  while j + 1 < xs.len and xs[j] < xs[j + 1] {
    j = j + 1
  }
  return j
}
int n = @as(int, @args().len)
@println(rises([n, 2, 3, 1]))
