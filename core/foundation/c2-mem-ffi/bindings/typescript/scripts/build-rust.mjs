import { buildReleaseLibrary } from './cargo-tools.mjs';

try {
  buildReleaseLibrary();
} catch (error) {
  console.error(error.message);
  process.exit(1);
}
