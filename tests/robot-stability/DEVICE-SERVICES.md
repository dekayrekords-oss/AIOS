# P05 • Input, storage and audio services

Only synthetic reports enter these host adapters. No host device handle,
hardware discovery, removable drive, endpoint, device interrupt, audio stream
or guest is opened. The trusted supervisor owns all service instances,
supplies caller identities and observes time. These models do not establish
real-time performance, physical hotplug behavior or a production security boundary.

A Seat receives ordered full keyboard reports and relative primary-pointer
reports. It covers letters, digits, core navigation and common modifiers.
The desktop receives at most one logical event per report. A discontinuity,
unsupported code, duplicate key, ambiguous chord or lost held-state heartbeat
produces Disconnect. Held-state samples are due within 250 synthetic ms.
Rearm requires separate neutral samples from both devices. Detach and clock
regression permanently retire a seat. The supervisor must deliver each
disconnect even when ordinary input is withheld.

Playback starts muted. Two distinct owners may queue one block each. A block
has 64 signed 16-bit stereo frames. Gains are unsigned multiples of 1/256 up
to unity. The mixer accumulates in 32 bits and saturates once after summation.
Missing or muted audio is silent. Muting flushes playback. The microphone has
a separate exclusive grant and is always disabled in the reference profile.
A separate opt-in test uses generated samples to test revocation.

One bay holds one attachment and one copied write up to the publication limit.
Only the trusted supervisor supplies Media and authorizes access. The same
in-memory medium identity, owner and fresh ticket must be recovered after
removal. Reconnection never initiates a write. An explicit flush first compares
the recorded transaction, original revision and exact content. It acknowledges
a prior complete commit without repeating it, retries from the unchanged prior
revision, or refuses conflicting history. Abandoning an intent is not a receipt.
Only the disk's stable bytes model surviving a power cut. Process identity and
the in-memory intent do not survive an actual restart. A persistent installer
would require independent identity and recovery storage.
