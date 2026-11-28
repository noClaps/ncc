// Shifts and powers on every integer type, with constant and variable operands. Release
// builds check them inline; the results must match the runtime helpers of debug builds.
str[] argv = @args()
int one = @as(int, argv.len)
uint uone = argv.len
// a byte that is 1 at run time
mut byte bone = 0
mut uint q = 0
while q < uone {
  bone = bone + 1
  q = q + 1
}

int k = one * 3
@println(one << k)
@println((0 - one) << 63)
@println((one - 1) << (k * 21))
@println(one << 62)
@println((0 - 40 * one) >> 3)
@println((40 * one) >> k)
@println((0 - one) >> 63)
@println(uone << 63)
@println((uone * 40) >> @as(uint, k))
@println(bone << 7)
@println((bone * 200) >> 3)
@println((k + 2) ** 0)
@println((k + 2) ** 3)
@println((0 - k) ** 5)
@println(k ** (k + 10))
@println((uone + 1) ** 63)
@println((bone + 2) ** 5)
@println(one ** (0 - one * 0))
