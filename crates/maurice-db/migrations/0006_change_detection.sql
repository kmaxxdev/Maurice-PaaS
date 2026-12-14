-- Change detection for built services (issue #41). Everything is nullable or defaulted,
-- so existing services and deployments keep loading and rendering the same units.

-- Input patterns (globs from the repository root; empty = the whole build context)
-- and the Dockerfile stage to build (`--target`).
alter table services
    add column build_inputs jsonb not null default '[]'::jsonb,
    add column build_target text;

-- What a deployment was built from: the input hash, a summary of the inputs, the commit
-- the inputs last changed in, the image reference it ran, and whether an existing image
-- was reused instead of built. `base_digests` is reserved for the base images a build
-- used ("refresh bases"); nothing writes it yet.
alter table deployments
    add column input_hash   text,
    add column inputs       jsonb,
    add column input_commit text,
    add column image_ref    text,
    add column build_reused boolean,
    add column base_digests jsonb;
