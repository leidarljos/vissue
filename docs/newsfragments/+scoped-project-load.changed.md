`list -p` and `schedule -p` read the named project instead of the whole
tracker. `schedule -p` and `schedule_layout` still honor a cross-project
`:ORDERED: t` parent. Project discovery skips `<project>/issues/` shard
directories. Scheduling uses wavesched 0.1.2.
