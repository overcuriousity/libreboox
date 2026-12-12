# Vendored: Tango ADB (`@yume-chan/*`), one ES module

`adb.mjs` is the browser runner's adb client (WebUSB transport, browser-held RSA key in IndexedDB,
shell and sync). It is a bundle of these npm packages, all **MIT** (their licence files are
`LICENSE-yume-chan-<name>.txt` next to it). It uses no WebAssembly and no `eval`, so the page's CSP
stays oc-kit's (manifest SEC-01, SEC-06).

The adb key: `adb-credential-web` generates an RSA key with WebCrypto and keeps it as **exportable
PKCS#8** in the browser's IndexedDB (database "Tango", store "Authentication"), readable by any
script of this origin. The tablet trusts that key once the owner taps Allow.

| package | version | SHA-256 of the registry tarball |
|---|---|---|
| `@yume-chan/adb` | 2.6.4 | `1976f09eff460f3166d7eb15b73f0cc7438bcd5422fe2134618651992a063666` |
| `@yume-chan/adb-daemon-webusb` | 2.3.2 | `f4a4c5c3ad3ab23376b8b474790e81299322bc50b06a7a9a15efb5397b0376fa` |
| `@yume-chan/adb-credential-web` | 2.1.0 | `000f2f4447407843ac3617b8bfa46bb8739fca94adac6ccddbaed70f057cd111` |
| `@yume-chan/async` | 4.2.2 | `e5cc5171f82f783cb8d6b258db1622cfae8b3625c0cc75256b8ba8c4508c67d4` |
| `@yume-chan/event` | 2.0.0 | `4cdd913416656b411102aa4c537f362542d82fafbe45384930f642d27fce12ab` |
| `@yume-chan/no-data-view` | 2.0.0 | `77d0cda8381bb817843a791939260db930cabbc27685f307e18ac9db69216fcc` |
| `@yume-chan/stream-extra` | 2.6.1 | `53ad5a4a6f5626fe97ab4fb20d0504aaae4db9cd7ac817393c41c5243e0ecc3d` |
| `@yume-chan/struct` | 2.3.2 | `90461ffc34b3292ea0344f07d6b6244d95879088c3ebce1bac72fca36ff1e72c` |

The tarballs' sha512 matches the registry's `dist.integrity`. `@types/w3c-web-usb` (a dependency of
`adb-daemon-webusb`) holds TypeScript types only and is not part of the bundle.

## Building it

`sh scripts/vendor-adb.sh bundle` (from the repository root; needs only curl) downloads the
tarballs above, checks each SHA-256, extracts them, downloads esbuild **0.28.2**'s native binary
for the build machine (npm `@esbuild/<platform>`, tarball SHA-256 pinned in the script for
linux-x64, linux-arm64, darwin-arm64 and darwin-x64; each matches the registry's sha512 integrity)
and runs, in the extracted tree:

```
esbuild entry.mjs --bundle --format=esm --platform=browser --target=es2022 \
  --legal-comments=inline --charset=utf8 --outfile=adb.mjs --log-level=warning
```

with `entry.mjs`:

```js
export { Adb, AdbDaemonTransport } from "@yume-chan/adb";
export { AdbDaemonWebUsbDevice, AdbDaemonWebUsbDeviceManager } from "@yume-chan/adb-daemon-webusb";
export { default as AdbWebCredentialStore } from "@yume-chan/adb-credential-web";
export { ReadableStream } from "@yume-chan/stream-extra";
```

The build is reproducible: two runs give the same bytes, SHA-256
`a5282ac4fa50108ad71c319555c4d83c46d962be749d3ba5aba612405ce392d6` for `adb.mjs`.

## Sources

`sh scripts/vendor-adb.sh fetch DIR` downloads the eight tarballs and checks them against the hashes
above. The tarballs hold the packages' TypeScript sources (`src/`) next to the compiled `esm/` the
bundle is made from. Releases carry no vendored source archive (AGENTS.md, Deviations: OPS-07).
