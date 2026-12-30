# Desktop transfer boundary

The optional workspace requires two exact opt files in the standard firmware directory. The values of opt/aios.boot and opt/meow.workspace must be desktop and workspace-v1. Any other opt file rules out this profile. The caller must separately own the keyboard, mouse, processor timebase and display. File names and tokens come from a test configuration and grant no access to private data.

The model repaints a 1120 by 700 surface, centered in the visible area, with black margins. Rows preserve framebuffer pitch padding. Each write must verify its descriptor again under the real display lock. Partial writes can be visible. They stop the session and invalidate pending work. An explicit completion clears the visible area. The owner must also handle clear failures and disconnects. It must discard pending input at both handoffs.

All tests use byte streams, application memory and synthetic surfaces. UEFI libraries are compiled without running firmware or opening devices. These tests say nothing about disk persistence, boot success or physical timing.
