// expect: `str` has no member `x`.
fn get_x<type T>(T v) int {
  return v.x
}
str s = "a"
_ = get_x<str>(s)
