// A `for` loop reads only the length of what it iterates, so it takes no reference to it:
// the element stores in the body find the array unshared and do not copy it.
// reject-c: = rt_
mut int[] a = [1, 2, @as(int, @args().len)]
for i in a {
  a[i] = a[i] * 2
}
@println(a)
