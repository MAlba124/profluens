# TLA+ checks

```bash
# All specs. JOBS=1 runs the checks one by one
nix shell nixpkgs#tlaplus --command bash core/tla/check.sh

# The specs whose name contains a word
nix shell nixpkgs#tlaplus --command bash core/tla/check.sh ReactorPunt
```
