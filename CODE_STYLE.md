<!-- SPDX-FileCopyrightText: The endjine authors -->
<!-- SPDX-License-Identifier: MPL-2.0 -->

# Rust code style

## Preface

Keep in sync with the template file in <https://github.com/uklotzde/rust-template>.

## General

These rules apply to new and modified code. Do not refactor unrelated code or break the public API
only to comply with them.

When in doubt prefer simple over complex code.

## Types

Prevent bugs at runtime by using the type system extensively. Make invalid states unrepresentable
where practical.

Prefer parsing into a type that guarantees validity over validating a value and passing it on
unchanged.

Prefer enums over `bool` parameters and over combinations of `Option` fields that exclude each
other.

Prefer exhaustive `match` expressions over a wildcard `_` arm for enums defined in the same crate.
The compiler then reports all places that need to be revisited when adding a variant.

Prefer destructuring over direct field access when using multiple fields of a type. Avoid ignoring
fields with `..`, so that the compiler reports all places that need to be revisited when adding a
field. If often only a few out of many fields are needed, consider extracting those fields into a
separate type.

## Functions

Prefer functional, stateless, and synchronous code. Local mutation is fine if it is simpler or
avoids allocations.

Prefer free functions that only receive what they need, e.g. `&str`, over methods that depend on the
whole `self`.

Avoid allocations. Prefer borrowing over cloning, and return borrowed slices, iterators, or `Cow`
instead of owned values if the caller does not need ownership. Do not `collect()` only to iterate
again. Write into a buffer provided by the caller or reuse a local buffer instead of creating
temporary strings.

Pass in the current date or time, randomness, and configuration as arguments instead of accessing
them implicitly.

## Errors

Return `Result` or `Option` for everything that could fail depending on the input. Never panic on
invalid input, i.e. avoid `unwrap()`, `expect()`, and unchecked indexing or slicing outside of
tests.

Use `debug_assert!` only for documenting and checking internal invariants, never for validating
input.

Prefer error enums with meaningful variants over opaque errors in the public API.

## Lints

Fix the cause of a warning instead of suppressing it. If suppressing is unavoidable, use
`#[expect(...)]` instead of `#[allow(...)]` with the narrowest possible scope and state the reason.
