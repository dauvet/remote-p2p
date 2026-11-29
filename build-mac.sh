```bash
#!/bin/bash

cd "$(dirname "$0")"

echo "========================================"
echo "Building P2PKM UI - macOS Release"
echo "========================================"

mkdir -p "mac"

if cargo build --release \
  --manifest-path "apps/p2pkm-ui/src-tauri/Cargo.toml" --target-dir mac; then

    echo ""
    echo "[SUCCESS] Build completed!"
    echo "Output: mac/release"

else
    echo ""
    echo "[ERROR] Build failed!"
fi

echo ""
read -n 1 -s -r -p "Press any key to exit..."
echo ""
```