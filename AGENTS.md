<!-- SPDX-FileCopyrightText: The endjine authors -->
<!-- SPDX-License-Identifier: MPL-2.0 -->

# AGENTS.md

## Before implementing

Before starting work on an issue, feature, or bug fix, check whether architectural issues are making
the implementation harder than it needs to be (e.g. a misplaced file, a missing abstraction, a
boundary violation). Fix those first, then implement the requested change on top of it.

## Implementation decisions

When an implementation decision isn't covered by this doc or explicitly discussed with the user,
default to industry standards rather than inventing a bespoke approach.

## Code style

Read and follow [CODE_STYLE.md](CODE_STYLE.md) before writing, modifying, or reviewing Rust code.
