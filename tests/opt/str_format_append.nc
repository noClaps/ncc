// Appending interpolated text to a string writes the text into it from the builder, without
// making a string of the text first; text that reads the string itself is built first.
// expect-count: 1 nc_str_sb_into(&
// expect-count: 1 nc_sb_finish(
fn csv(int n) str {
  mut str s = ""
  mut int i = 0
  while i < n {
    s = s <> "{i}é,"
    i = i + 1
  }
  s = s <> "[{s.len}]"
  return s
}
str out = csv(@as(int, @args().len) + 2)
@println(out, " ", out.len)
