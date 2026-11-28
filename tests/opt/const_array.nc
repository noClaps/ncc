// A constant global array is built once and read where it is used: only expressions that fold
// to a value take its literal, so a loop that indexes it does not build it on every iteration.
// expect-count: 1 nc_arr_of(
// expect-c: puts("30 3")
int[] primes = [2, 3, 5]
int n = @as(int, @args().len)
mut int s = 0
for i in primes {
  s = s + primes[i] * n
}
@println(s)
@println(primes[0] * 15, " ", primes.len)
