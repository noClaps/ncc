// expect: I expected `str`, but found `C`.
type C = str
fn f(str a) {
}
C c = "x"
f(c)
