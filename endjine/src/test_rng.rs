// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

/// Deterministic pseudo-random numbers (xorshift).
pub(crate) struct TestRng(pub(crate) u64);

impl TestRng {
    pub(crate) const fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        #[expect(clippy::cast_possible_truncation, reason = "test")]
        let next = self.0 as usize;
        next
    }

    pub(crate) fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            items.swap(index, self.next() % (index + 1));
        }
    }

    pub(crate) fn permutation(&mut self, len: usize) -> Vec<usize> {
        let mut items = (0..len).collect::<Vec<_>>();
        self.shuffle(&mut items);
        items
    }
}
