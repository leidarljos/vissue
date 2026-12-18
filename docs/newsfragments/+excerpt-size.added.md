`body-excerpt` and `recall --excerpts` take `--lines` and `--chars`.
`VISSUE_EXCERPT_LINES` and `VISSUE_EXCERPT_CHARS` set the defaults.
A flag wins over its variable.
Zero, a negative, or a non-number is refused.
A line cap above 10000 is refused.
A character cap above 1000000 is refused.
`recall` refuses those flags without `--excerpts`.
