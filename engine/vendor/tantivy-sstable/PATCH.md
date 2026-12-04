# Pinned SSTable dependency

Source: `tantivy-sstable` 0.7.0 from crates.io, archive SHA-256
`8a2cfc3ac5164cbadc28965ffb145a8f47582a60ae5897859ad8d4316596c606`.
The upstream commit is `9e63fc508153ef770f9ff980c8fa2f11e8e2e6db`.
The original crate files are retained, except its independent Cargo.lock;
LICENSE and AUTHORS come from that exact upstream commit.

The allocation patch releases spare capacity after a stored SSTable boundary
key is shortened. Otherwise a short separator retains the original record's
entire string allocation until the SSTable is finished, including during merges. It changes allocation
ownership, not keys, addresses, serialization or the storage format.

Remove the local Cargo override when an upstream release includes this fix.
