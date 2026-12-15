import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";
import { readFile, readFileSync } from "node:fs";
import { createHash } from "node:crypto";
import path from "node:path";

const releaseAssets = [
  { fileName: "docs/openapi.json", source: path.resolve(__dirname, "../contracts/openapi.json") },
  { fileName: "catalog/artcraft-v1.json", source: path.resolve(__dirname, "../catalog/artcraft-v1.json") },
];
const publicReleaseAssets = [
  "brand/tokencraft-hero-centered-prism-light.webp",
  "brand/tokencraft-hero-centered-prism.webp",
  "brand/tokencraft-mark.svg",
];
const sourceRevision = process.env.TOKENCRAFT_SOURCE_REVISION;

function releaseAssetPlugin(): Plugin {
  let launcherApi = false;
  let staticPreview = false;
  let apiOrigin: string | undefined;
  let revision: string | undefined;
  let publicDir: string;
  return {
    name: "release-assets",
    apply: "build",
    configResolved({ env, publicDir: configuredPublicDir }) {
      publicDir = configuredPublicDir;
      launcherApi = env.VITE_TOKENCRAFT_PACKAGED === "true";
      staticPreview = env.VITE_TOKENCRAFT_STATIC_PREVIEW === "true";
      apiOrigin = env.VITE_API_BASE_URL || undefined;
      if (launcherApi && apiOrigin) {
        throw new Error("A packaged console uses the launcher API port. Clear VITE_API_BASE_URL.");
      }
    },
    buildStart() {
      revision = sourceRevision;
      if (!revision && process.env.TOKENCRAFT_REQUIRE_SOURCE_REVISION === "1") {
        this.error("Set TOKENCRAFT_SOURCE_REVISION for a revision-verified console build.");
      }
      if (revision && (revision.length !== 40 || !/^[a-f0-9]{40}$/.test(revision))) {
        this.error("Use a full lowercase Git SHA for the source revision.");
      }
      for (const { fileName, source } of releaseAssets) {
        this.addWatchFile(source);
        this.emitFile({ type: "asset", fileName, source: readFileSync(source) });
      }
      if (!launcherApi && (revision || staticPreview)) {
        for (const name of publicReleaseAssets) this.addWatchFile(path.join(publicDir, name));
      }
    },
    generateBundle: {
      order: "post",
      handler(_options, bundle) {
        if (!revision && !launcherApi && !staticPreview) return;
        let indexSha256: string | undefined;
        let assetsSha256: Record<string, string> | undefined;
        if (!launcherApi) {
          const index = bundle["index.html"];
          if (index?.type !== "asset") this.error("The console build is missing index.html.");
          indexSha256 = createHash("sha256").update(index.source).digest("hex");
          const files = Object.keys(bundle).filter((name) => /\.(js|css|woff2)$/.test(name));
          if (!files.some((name) => /\.(js|css)$/.test(name))) this.error("The console build is missing its JavaScript and CSS.");
          assetsSha256 = Object.fromEntries([...files, ...publicReleaseAssets].sort().map((name) => {
            const file = bundle[name];
            const bytes = file ? (file.type === "chunk" ? file.code : file.source) : readFileSync(path.join(publicDir, name));
            return [name, createHash("sha256").update(bytes).digest("hex")];
          }));
        }
        this.emitFile({
          type: "asset",
          fileName: "release.json",
          source: JSON.stringify({
            source_revision: revision || undefined,
            launcher_api: launcherApi || undefined,
            static_preview: staticPreview || undefined,
            api_origin: apiOrigin,
            index_sha256: indexSha256,
            assets_sha256: assetsSha256,
          }) + "\n",
        });
      },
    },
  };
}

export default defineConfig({
  define: {
    __TOKENCRAFT_SOURCE_REVISION__: JSON.stringify(sourceRevision || null),
  },
  plugins: [
    react(),
    releaseAssetPlugin(),
    {
      name: "serve-release-assets",
      configureServer(server) {
        server.middlewares.use((request, response, next) => {
          const pathname = request.url?.split("?", 1)[0];
          const asset = releaseAssets.find(({ fileName }) => pathname === `/${fileName}`);
          if (!asset || (request.method !== "GET" && request.method !== "HEAD")) {
            return next();
          }
          readFile(asset.source, (error, bytes) => {
            if (error) return next(error);
            response.setHeader("Content-Type", "application/json");
            response.setHeader("Content-Length", bytes.length);
            response.setHeader("Cache-Control", "no-cache");
            response.end(request.method === "HEAD" ? undefined : bytes);
          });
        });
      },
    },
  ],
  resolve: {
    alias: { "@": path.resolve(__dirname, "src") },
  },
  // Fonts stay files, because the console's CSP allows fonts only from its own origin, not data: URIs.
  build: { assetsInlineLimit: (file) => (/\.woff2?$/.test(file) ? false : undefined) },
  server: { port: 3000 },
});
