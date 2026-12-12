---------------- MODULE CheckpointInputs ----------------
VARIABLES manifest, saved, reused
vars == <<manifest, saved, reused>>
Identity(m) == <<"same source", m>>
Init == /\ manifest = "loose" /\ saved = <<>> /\ reused = FALSE
Edit == /\ manifest' = IF manifest = "loose" THEN "strict" ELSE "loose"
        /\ UNCHANGED saved /\ reused' = FALSE
Run == /\ UNCHANGED manifest
       /\ reused' = (saved = Identity(manifest))
       /\ saved' = IF reused' THEN saved ELSE Identity(manifest)
Next == Edit \/ Run
ValidReuse == reused => saved[2] = manifest
=========================================================
