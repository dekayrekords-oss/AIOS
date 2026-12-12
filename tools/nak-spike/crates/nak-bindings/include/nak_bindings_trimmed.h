/* Trimmed drop-in for Mesa's src/nouveau/compiler/nak_bindings.h at
 * a667be68f11224477d19aebaabc96ea2bc9e2fcf. The in-tree header pulls in the
 * nouveau winsys and libdrm for the hardware tests only; this spike compiles
 * NAK without a GPU or winsys, so only the compiler's own headers are needed.
 */
#include "nak.h"
#include "nak_private.h"