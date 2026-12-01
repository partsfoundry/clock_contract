# Changelog

Dates are UTC. One line per release, what changed and why, so a reader of the diff has the
sentence beside it.

## Unreleased

- First version.
- The word indices of the page are public constants, so a reader in another language copies them
  from the crate rather than from prose.
- `Reading` derives `Hash` and `Default`, the default being the unknown reading of a zeroed page.
- `Reading::since_unix_epoch` gives the time as a `core::time::Duration`.
- The policy's time parameters are all spelled `*_unix_nanoseconds`.
- The package lists what it ships, and names its documentation page.
- `VERSION` is the pair 1.0 (`1 << 16`): the breaking part in the high half, the additions part
  held at zero. Before, it read as 0.1.
- `MAGIC` is `*b"CLOCKv01"`, eight bytes that read the name in memory on every target, and
  `MAGIC_WORD` is the page's first word. Before, the page stored the word natively, and it read `10vKCOLC`
  on a little-endian target, so a reader built before this change reads a new page as no clock.
- The state, status, opcode and clock-source words are types over their wire integers (`State`,
  `Status`, `Operation`, `real_time_clock::Binding`), so a status cannot pass as a state. A value
  the crate does not name survives a read.
- `request`, `operation` and `OPERATION_SHIFT` sit at the root, and `Operation::decode` refuses a
  request word that sets a reserved bit.
- `ClockPage::new` takes a pointer to the page, not an address in a `u64`.

## BUGS

- The template's lag check guards the CI pin, not this file; a change that matters to a user of
  the crate belongs in a release line here.
