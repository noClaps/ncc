---
title: Struct
---

There are no classes in the language, so structs are the next best option. Structs can be defined using the `struct` keyword and a label, which will then be used as the "type".

```nc
struct Fraction {
  int numerator
  int denominator
}

Fraction my_frac = Fraction{.numerator = 10, .denominator = 31}
```

Members of a struct can be accessed with `<struct>.<member>`.

If your struct is mutable, you can update any of its members:

```nc
test "mutable struct" {
  mut Fraction my_frac = Fraction{.numerator = 1, .denominator = 10}
  my_frac.numerator = my_frac.numerator * 2

  assert my_frac == Fraction{.numerator = 2, .denominator = 10}
}
```

All struct fields are always public and can be used outside their modules. You can prefix your fields with `_` if you'd like to mark them as internal, and they will not be suggested in LSP completions and will emit a compiler warning if used, but will not stop compilation.
