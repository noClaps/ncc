// String literals are static: storing one takes no reference.
// reject-c: rt_8((&ls
// expect-c: = (&ls
mut str s = "start"
mut str[] xs = ["a", "b"]
int n = @as(int, @args().len)
mut int i = 0
while i < n {
  s = "loop"
  xs[0] = "c"
  i = i + 1
}
@println(s, " ", xs)
