A release of every claim one holder has, `vissue normalize`,
`vissue secret rekey` of all ids and `vissue migrate-ledger` now lock
every project before they read.
They keep those locks until they finish.
A `vissue migrate-ledger --dry-run` still reads without a lock.
A `vissue release --dry-run` now takes every exclusive lock, where it
took none before.
A release used to lock the files it rewrote, all at once.
`vissue normalize` locked one board at a time, even a board it left
unchanged.
The other two locked one project board at a time.
So `vissue show` of a refiled issue did not wait for them, and a write
to one issue in another project could land in the middle.
