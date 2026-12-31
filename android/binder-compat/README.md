# Binder compatibility for development cells

Droidloom uses a private Binder filesystem inside each Android cell. The Aston
host kernel currently has no active Android SELinux LSM, so it cannot translate
Binder transaction security IDs into Android security-context strings.

Patches `0001` to `0004` keep Android's Binder ABI and service implementations
intact while adapting that missing kernel facility only when `DROIDLOOM_CELL`
is present:

- `0001` prevents the context manager from requesting unsupported transaction
  security contexts.
- `0002` lets servicemanager use its existing PID-context fallback.
- `0003` prevents ordinary service nodes from requesting unsupported transaction
  contexts and supplies the synthetic development-cell context used by the
  libselinux compatibility layer.
- `0004` stands in for the registration policy SELinux would give: the
  authentication service's names (fingerprint, gatekeeper, its shared-secret
  participant) register only from root, KeyMint's only from its own user, and
  a name a live service holds registers again only from that process.

`0005` is about the host's Binder driver. Linux before 6.12, and some drivers
built apart from the kernel, cannot report frozen processes. Asking for those
reports then succeeds and nothing is ever reported, so the camera and sensor
services accept their listeners.

Outside a marked Droidloom cell, all upstream SID behavior remains unchanged.
The development cell relies on the host sandbox as its security boundary;
production confinement must not claim Android SELinux isolation until the
kernel facility and policy are present.
