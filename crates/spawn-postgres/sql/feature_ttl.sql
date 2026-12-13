-- Online runtime probe observations attributable to features via scenario,
-- file, or route mapping (issue #754). Executed inside PostgresStore::migrate
-- right after schema.sql under the same exclusive L0 migration lock.
-- Read-only by spawn_reader; never written by FeatureMap and never substitutes
-- for cryptographic verification.
create table if not exists mission_feature_runtime_probes (
    mission_id     bigint  not null,
    target_kind    text    not null check (target_kind in ('scenario', 'file', 'route')),
    target         text    not null,
    commit         text    not null,
    status         text    not null check (status in ('healthy', 'red')),
    source         text    not null,
    detail         text,
    observed_at_ms bigint  not null,
    expires_at_ms  bigint  not null check (expires_at_ms > observed_at_ms),
    primary key (mission_id, target_kind, target)
);

do $$
declare
    v_login text;
begin
    execute 'revoke all on table mission_feature_runtime_probes from public';
    foreach v_login in array array[
        'spawn_reader', 'spawn_supervisor', 'spawn_human', 'spawn_node_gateway'] loop
        execute format('revoke all on table mission_feature_runtime_probes from %I',
                       spawn_login_role(v_login));
    end loop;
    execute format('grant select on table mission_feature_runtime_probes to %I',
                   spawn_login_role('spawn_reader'));
end
$$;
