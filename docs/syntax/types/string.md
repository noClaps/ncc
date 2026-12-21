---
title: String
---

Strings are defined as an array of [characters](../character):

```nc
type str = char[]
```

Of course, this is all internal, and they will be represented to you as `"string"`. However, this will allow you to access the length of the string with `<string>.len`.

```nc
str my_string = "cookie 🍪"

for _, c in my_string {
  @print(c)
}
// c
// o
// o
// k
// i
// e
//
// 🍪
```

## Format strings

You can insert values into format strings using `{<value>}`:

```nc
@print("This is a string with a number inside: {5 + 2}")
// This is a string with a number inside: 7
```

If you'd like to escape the `{}` characters, you can simply add a backslash `\{}`:

```nc
@print("This is an escaped string with an expression inside: \{5 + 2}")
// This is an escaped string with an expression inside: {5 + 2}
```

## Multiline strings

You can declare a multiline string using `"""`. This will also dedent the string to the position of the closing `"""`, and also escape any `"` inside. The newline after the opening `"""` and before the closing `"""` are stripped. For example:

```nc
str my_string = """
  Hello World
    Indented line
  Unindented line
  """

@println(my_string)
```

will output

```
Hello World
  Indented line
Unindented line
```

You can also use values inside multiline strings using the same syntax as described in [Format strings](#format-strings). For example:

```nc
@println("""
3 + 5 = {3 + 5}
8 + 10 = {8 + 10}
""")
```

will output:

```
3 + 5 = 8
8 + 10 = 18
```
