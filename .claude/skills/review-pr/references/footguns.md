# Footguns

Use the language with the most changed lines, plus the cross-language list. Flag a match that is present in the diff. Do not comment when the pattern is absent.

## Python

- Negative slicing on Django QuerySets raises `AssertionError`. `qs[-1]` and `qs[:-1]` are not supported. Order with `.order_by()` and use `.first()` or `.last()`.
- `is` for value comparisons. Use `==` for ints and strs. `is` only works on identity.
- `{}.fromkeys(keys, [])` shares one list across every key. Use a comprehension.
- Mutable default arguments (`def f(x=[]):`) share the list across calls.
- Passing an async function to a sync helper does not await it. `for x in items: await ...` does.
- `hash()` for cache keys is non-deterministic across processes. Use `hashlib` for a stable key.
- A blanket `except Exception` hides bugs. Prefer a specific exception.

## JavaScript

- `array.forEach(async x => await ...)` does not wait. Use `for...of` with `await`, or `Promise.all(array.map(...))`.
- `if (count)` skips `count === 0`. Use `count != null` or `count > 0` for a number.
- An async call without `await` returns a Promise. That value is always truthy and never throws.
- `Object.keys` sorts integer-like keys numerically before other string keys.
- `==` coerces (`'0' == false`, `null == undefined`). Use `===` unless the coercion is the point.

## TypeScript

- `forEach` with an async callback does not wait.
- `x as Foo` asserts a type. It does not validate one.
- `x!` silences the type checker and does not prevent null at runtime. Flag it on a value that can be nullish.
- `Promise.all` rejects on the first failure and does not cancel the others.
- A floating promise drops both the error and any later step.
- `value || fallback` replaces `0`, `''`, and `false`. Use `??` when only null or undefined should fall back.

## Go

- `for _, v := range xs { go func() { use(v) }() }` captures one `v` for every goroutine before Go 1.22. Pass `v` as a parameter.
- A nil pointer stored in an interface is not a nil interface. A typed-nil `error` is a classic case.
- `defer` evaluates its arguments at the defer line, and runs the call at return.
- `defer f.Close()` discards the error. The error matters when `Close` flushes.
- A slice shares its array. `b := a[2:5]; b[0] = 99` writes `a[2]`.
- A value receiver cannot mutate the receiver, and it copies a mutex.
- `:=` inside a block can shadow `err`. The outer `err` never sees it.
- Returning on a non-fatal sentinel fails the whole operation.
- A return between acquiring a resource and `defer x.Close()` leaks the resource.

## Java

- `Integer` `==` is false outside the cached -128..127 range. Use `.equals()` for boxed types.
- `String.split` drops a trailing empty match unless the limit is `-1`.
- `SimpleDateFormat` is not thread-safe. Use `DateTimeFormatter`.
- Mutating a collection during iteration throws `ConcurrentModificationException`. `Iterator.remove()` is the safe mutation.
- `equals()` without `hashCode()` breaks hash collections.
- Unboxing a missing `Map.get` throws `NullPointerException`.
- `Optional.get()` without `isPresent()` throws `NoSuchElementException`.
- A named provider lookup that falls through to the platform default returns the wrong provider.

## Ruby

- `||=` runs the right side when the left side is `false`, not only when it is `nil`.
- `map` builds an array. Use `each` for a side effect.
- `^` and `$` match line boundaries. Use `\A` and `\z` for the whole string.
- `.send` ignores private and protected. Use `public_send` unless the bypass is intended.
- A `?` method that mutates state is called as a pure read.
- `rescue nil` swallows every `StandardError`.
- A new `before_save` or `after_commit` that does I/O hides the side effect inside `save!`.

## Cross-language

- A regex that should match a whole value needs anchors. `pattern.match(s)` can match a substring.
- `indexOf` or a substring check on an origin or hostname matches a lookalike domain. Parse the URL and compare the host exactly.
- A check followed by a write is a race. Use an atomic upsert, a unique constraint, or a lock.
- A file, socket, connection, cursor, or lock without a scoped release leaks on an exception or an early return.
