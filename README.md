# panoramax-jxl-proxy

Serves Panoramax pictures stored as JPEG XL. Clients that send `Accept: image/jxl` get the JXL file. Other clients get a JPEG: the original JPEG rebuilt with `djxl` where possible, else a re-encoded one. Files above `--passthrough-bytes` are resized to `--resize-width` and sent as JPEG. A missing derivative falls back to the HD original.

```
cargo build --release
panoramax-jxl-proxy --permanent-root <dir> --derivatives-root <dir>
```

See `panoramax-jxl-proxy --help` for options and `panoramax-jxl-proxy.service` for a hardened systemd unit.
