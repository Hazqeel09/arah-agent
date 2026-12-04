# Taped Compositional Dataflow IR & Lean 4 Verification (`arah-tape`)

`arah-tape` (`crates/arah-tape`) provides `arah-agent`'s compositional execution substrate, designed so multi-chain scientific pipelines (e.g., `demotic.oracle -> arah.verifier`, or future native taped Arah architectures) are structurally verified, content-addressed, and formally checkable.

## 1. `OneProducer` `TapeStore` & Non-Markov `Drop != Discard`

- Every stored artifact gets a monotonic UID (`tape:<prefix>:<seq>`) allocated under strict **`OneProducer`** discipline: writing a second value to an existing UID fails closed with `ArahError::Tape`.
- Large values/blobs spill transparently to content-addressed `<state>/tape_blobs/<sha256>.blob` files while staying accessible through `tape://<uid>` in `InternalVFS`.
- **`Drop != Discard`**: Calling `drop_slot(uid)` records the artifact onto the tape with `non_markov_protected = true`. Its payload stays readable for downstream non-Markov consumers, `discard_slot(uid, false)` refuses deletion while consumers or protections exist, and `ContextManager` pins every UID in `TapeStore::live_drop_uids()` so compaction never loses live handles.

## 2. Dual Canonical Serialization Codecs

1. **ARAH Canonical JSON (`arah_canonical_dumps`, `arah_canonical_sha256`)**:
   - Sorted object keys, compact separators, and exact IEEE-754 float tagging (`{"$f": "0x1.8000000000000p+0"}`, `0x0.0p+0`, `-0x0.0p+0`, `nan`, `inf`, `-inf`) matching Python's `float.hex()` bit-for-bit.
2. **Ordered-JSON `TermDocument` (`schema_version = "arah-tape-term-v1"`)**:
   - Preserves key insertion order, distinguishes integers from floats (`2 != 2.0`), and preserves `-0.0` via explicit sign tracking in `DecimalNumber`.
   - `compress_shared_subterms()` deduplicates repeated compound subterms into `uid_repository` via `{"__ref__": uid}`.
   - `decompress()` enforces strict cycle detection on `uid_repository` references.

## 3. `TapeGraphIR` Structural Verification & Decoupled Digests

`verify_tape_graph(&ir)` computes two deliberately decoupled digests:

- **`cut_digest`**: SHA-256 over local per-chain structure (`chains`, `nodes`, `slots`) independent of cross-chain gluing.
- **`glue_digest`**: SHA-256 combining `cut_digest` with cross-chain `grabs`, `multi_grabs`, and `rewrites`. Re-gluing chains changes `glue_digest` while keeping `cut_digest` invariant.

Structural checks enforced fail-closed:

1. **`OneProducer`**: Every `TapeSlot` has a unique valid producer node in its declared chain.
2. **`HeterogeneousLink`**: Every `GrabSite` references an existing slot and consumer with matching `value_type`.
3. **`CopyDiscard`**: Multi-consumer fanout requires an explicit `MultiGrabTransfer` with `allow_copy_discard = true`.
4. **`NonMarkovDrop`**: Non-Markov dropped slots with live grabs must keep `must_preserve = true`.
5. **`PhasesShareDirection`**: Tarjan's SCC algorithm detects strongly connected components mixing `Covariant` and `Contravariant` chains (plus phase-group direction consistency).
6. **`GlobalGluedAcyclicity`**: Kahn's topological sort verifies the entire glued cross-chain hypergraph is acyclic.
7. **`BroadcastDeterminism`**: Rejects hoisting stochastic or effectful operations across an outer `broadcast_scope`.

## 4. Multi-Toolchain Lean 4 Axiom Auditor

`LeanVerifierBackend` discovers Lean 4 toolchains directly under `~/.elan/toolchains/*/bin/{lean,lake}` (respecting optional `preferred_pin` without requiring a global `elan default`), executes `lean` with `#print axioms <theorem_name>`, rejects `sorryAx` and any non-standard axiom outside `["propext", "Classical.choice", "Quot.sound"]`, and promotes passing receipts to `VerificationLevel::Formal`.
