# Changelog

Dates are UTC. One line per release, what changed and why, so a reader of the diff has the
sentence beside it.

## Unreleased

- First version.
- The word indices of the page are public constants, so a reader in another language copies them
  from the crate rather than from prose.
- `Reading` derives `Hash` and `Default`, the default being the unknown reading of a zeroed page.
- `Reading::since_unix_epoch` gives the time as a `core::time::Duration`.
- A build for a target with 32-bit pointers fails with a message, rather than dropping the high
  half of the page address.
- The policy's time parameters are all spelled `*_unix_nanoseconds`.
- The package lists what it ships, and names its documentation page.

## BUGS

- The template's lag check guards the CI pin, not this file; a change that matters to a user of
  the crate belongs in a release line here.
