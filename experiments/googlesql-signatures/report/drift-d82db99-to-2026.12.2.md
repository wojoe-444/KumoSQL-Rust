# Semantic drift: unreleased (d82db99a923a46571f543a13899dc791a7b6f743) to 2026.12.2 (2222014a4f44d99f2e2029f7fc315329ba451efd)

Written by `cargo run -- diff`. 7 of 8 inputs differ in bytes; 4 behavioural changes:

- cast added: Cast { from: "GEOGRAPHY", to: "JSON", cast: Explicit, cost: 2 }
- not represented removed: cast.cc: no VARIANT cast loop and no VARIANT gate in GetCastProperty; VARIANT casts are table rows only
- not represented added: cast.cc: GetCastProperty gates non-identity VARIANT casts on FEATURE_VARIANT_TYPE in code
- not represented added: cast.cc: the universal VARIANT casts are added by a loop over every TypeKind; not represented (VARIANT needs FEATURE_VARIANT_TYPE, off in both profiles)
