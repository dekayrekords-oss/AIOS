# Monitor readings in the memory workspace

Monitor reads only the processor count and memory counters supplied by the session owner. It adds a count of committed Projects entries, excluding the draft. There is no directory, document or action in the reply. The status feed cannot start an AI worker or approve access to anything.

The CPU count includes parked processors. The page pool reports the allocator's managed pages, with 4096 bytes per page. Its lock-free mirror may lag one allocator update. The heap uses a separate byte counter and its reserved limit. Their boundaries differ, so avoid adding these figures together. The page and heap gauges keep full precision for the filled width and truncate the labels to tenths of a MiB. The file gauge counts occupied slots. All data remains temporary.

Each update is a snapshot. The owner reads at most once every 500 ms while Monitor is in front on an idle, neutral turn. Background apps and open prompts get no periodic reads. A held input or a stalled controller can defer repainting. No freshness promise applies to frozen pixels. On redraw, values older than a second become unavailable. A missing or inconsistent reading clears the previous values. The session clock provides the sample time.

The regression checks inject processor and memory values into the same path used by the separate build. They do not measure the actual VM, physical memory usage, CPU utilization or model latency.
