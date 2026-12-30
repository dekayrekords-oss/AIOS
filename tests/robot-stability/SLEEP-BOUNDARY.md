# P06 • Power state boundaries

The reviewed ACPI code discovers tables and extracts device information.
It establishes no usable sleep state for this host model. No power register,
firmware method, timer, device, guest or operating system is operated.

1. A synthetic supervisor seals admission, expires the current session,
   drops queued audio, detaches input and blanks the output. In-flight image
   bytes remain quarantined and inaccessible to the next consumer.
2. Finish the one authorized pending publication. Verify the recovered image
   against the acknowledged transaction, then detach the volume. An ambiguous
   result goes to locked recovery without a new receipt.
3. Require trusted quiescence for the matching pending display lease, a clean
   media barrier and a new, single-use response for each step. The shutdown
   path ends here. Suspend admits a distinct wake request.
4. Require equal positive synthetic elapsed intervals from two observers
   within one day, checked addition and the exact reference display layout.
   Newly constructed input must acknowledge neutral keyboard and pointer state.
   Recheck the confirmed publication. Return to a blank, locked output.
5. A new independent authentication decision is required to mint another
   session. Every old response, fence and login object is stale.

The supervisor and independent time samples are trust assumptions. An offline
image observer is a test-only build feature. The simulated loss path preserves
the storage model's stable bytes in process and invalidates admission. It does
not prove that RAM is erased, that a platform survives real power loss or that
ACPI, display, input and credentials work after a physical restart.

The S05 preflight maps fictional inventories and operator results to stop, a
diskless trial proposal or a request for separate installation review. No
outcome is authority to write, run a guest or take control of a device.
