import { readBinaryInventory } from "./binary-inventory.ts";

export const {
  nativeBinaries: NATIVE_BINARIES,
  packages: SHIPPED_CARGO_PACKAGES,
} = readBinaryInventory();
