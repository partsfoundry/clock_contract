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
  `Status`, `Operation`), so a status cannot pass as a state. A value
  the crate does not name survives a read.
- `request`, `operation` and `OPERATION_SHIFT` sit at the root, and `Operation::decode` refuses a
  request word that sets a reserved bit.
- `ClockPage::new` takes a pointer to the page, not an address in a `u64`.
- `ClockPage` only reads. The writer's methods, `initialize` and `publish`, move to a new type,
  `ClockWriter`, whose `unsafe` constructor demands a read/write mapping of the whole page, so no
  safe call writes through a read-only mapping.
- `ClockWriter::try_publish` answers `None` instead of waiting when another writer holds the claim.
- `Reading` is `#[non_exhaustive]`, and `Reading::default()` is how code outside the crate builds
  one. `Reading::wall_nanoseconds` answers `None` while the clock is unknown, where the free
  function would hand back uptime since 1970.
- No state takes a value a refusal code takes, -4095 to -1 as a two's-complement word, and a
  test pins it.
- The `real_time_clock` module leaves the crate for the service that drives the hardware clock: no
  page reader and no proposer reads its values, and the identity does not name it.
- The crate page and the README carry an example that writes and reads a page, and one that
  builds a request.

## BUGS

- The template's lag check guards the CI pin, not this file; a change that matters to a user of
  the crate belongs in a release line here.
