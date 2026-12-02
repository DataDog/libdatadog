// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

/// An iterator that can yield items borrowing from itself.
///
/// Unlike [`Iterator`], the item type can depend on the lifetime of the borrow
/// used to call [`next`](LendingIterator::next). The iterator cannot be
/// advanced again while an item borrowing from it is still in use.
pub trait LendingIterator {
    /// An item that may borrow from the iterator for `'a`.
    type Item<'a>
    where
        Self: 'a;

    /// Returns the next item, or `None` if there are no more items.
    fn next(&mut self) -> Option<Self::Item<'_>>;

    /// Consumes the iterator and returns the number of remaining items.
    #[allow(unused)]
    fn count(self) -> usize;
}

/// Converts a value into a [`LendingIterator`].
pub trait IntoLendingIterator {
    /// The resulting lending iterator.
    type Iter: LendingIterator;

    /// Creates a lending iterator from this value.
    fn into_lending_iter(self) -> Self::Iter;
}
