import { defineConfig } from "vite";
import react from "@vitejs/plugin-react-swc";
import { fileURLToPath } from "node:url";

// https://vitejs.dev/config/
export default defineConfig({
	plugins: [react()],
	resolve: {
		alias: [
			{
				// Anchored so it matches the bare specifier only, leaving the
				// deep import inside the shim itself alone.
				//
				// `ezbase-ts` re-exports `StorageSharedKeyCredential`, which
				// exists only in @azure/storage-blob's Node build, so the SDK
				// cannot be bundled for the browser without this. See the
				// shim for the full explanation.
				find: /^@azure\/storage-blob$/,
				replacement: fileURLToPath(
					new URL("./src/shims/azure-storage-blob.js", import.meta.url),
				),
			},
		],
	},
});
