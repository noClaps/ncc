// expect-exit: 101
// expect-stderr: panic: string index out of bounds (tests/panic/str_index.nc:5)
// Indexing past the end of a string panics.
str s = "héllo"
@println(s[@args().len + 4])
