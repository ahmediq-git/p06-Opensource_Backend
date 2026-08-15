// Shim for `@azure/storage-blob` in the browser bundle.
//
// The published `ezbase-ts` SDK re-exports `StorageSharedKeyCredential` from
// `@azure/storage-blob` unconditionally. That symbol exists only in the
// package's Node build: it signs requests with the storage account key, which
// is deliberately absent from the browser build because shipping an account
// key to a browser would hand every visitor full control of the container.
//
// The result is that `ezbase-ts` cannot be bundled for the browser at all --
// Vite fails with "No matching export ... for import
// StorageSharedKeyCredential" before the dev server even starts. This is a
// pre-existing defect in the published SDK, not something the Rust port
// introduced; it breaks against the Bun server too.
//
// Everything real is re-exported from the genuine browser build. The missing
// symbol is supplied as a stub that throws if anything actually constructs it.
// Nothing does: blob storage is disabled server-side, so the SDK's Azure code
// paths are unreachable.
//
// Remove this shim once `ezbase-ts` stops re-exporting a Node-only symbol.

export * from "@azure/storage-blob/dist-esm/storage-blob/src/index.browser.js";

export class StorageSharedKeyCredential {
  constructor() {
    throw new Error(
      "StorageSharedKeyCredential is unavailable in the browser. " +
        "Blob storage is disabled in this build; use a SAS URL issued by the " +
        "server instead of an account key.",
    );
  }
}
