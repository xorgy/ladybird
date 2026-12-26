/*
 * Copyright (c) 2026, Luke Wilde <luke@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/Time.h>
#include <AK/Vector.h>
#include <LibDatabase/Database.h>
#include <LibWebView/HSTSStore.h>

namespace WebView {

static constexpr u32 HSTS_SCHEMA_BASELINE_VERSION = 1u;

ErrorOr<Database::MigrationOutcome> HSTSStore::migrate_schema(Database::Database& database, Database::MigrationMode mode)
{
    auto migrations = to_array<Database::Migration>({
        {
            .version = HSTS_SCHEMA_BASELINE_VERSION,
            .sql = R"#(
                CREATE TABLE IF NOT EXISTS HSTSPolicies (
                    domain TEXT PRIMARY KEY,
                    expiry_time INTEGER NOT NULL,
                    include_sub_domains BOOLEAN NOT NULL,
                    last_observed_time INTEGER NOT NULL
                );
           )#"sv,
        },
    });

    return database.migrate("HSTSPolicies"sv, migrations, mode);
}

ErrorOr<NonnullOwnPtr<HSTSStore>> HSTSStore::create(Database::Database& database, Database::Worker* worker, AK::Duration save_delay)
{
    Statements statements {};

    statements.insert_policy = TRY(database.prepare_statement("INSERT OR REPLACE INTO HSTSPolicies (domain, expiry_time, include_sub_domains, last_observed_time) VALUES (?, ?, ?, ?);"sv));
    statements.delete_expired = TRY(database.prepare_statement("DELETE FROM HSTSPolicies WHERE (expiry_time < ?);"sv));
    statements.select_all_policies = TRY(database.prepare_statement("SELECT domain, expiry_time, include_sub_domains, last_observed_time FROM HSTSPolicies;"sv));

    return adopt_own(*new HSTSStore { PersistedStorage { database, statements }, worker, save_delay });
}

NonnullOwnPtr<HSTSStore> HSTSStore::create()
{
    return adopt_own(*new HSTSStore { OptionalNone {}, nullptr, {} });
}

HSTSStore::HSTSStore(Optional<PersistedStorage> persisted_storage, Database::Worker* worker, AK::Duration save_delay)
    : m_persisted_storage(move(persisted_storage))
{
    if (!m_persisted_storage.has_value())
        return;

    auto policies = m_persisted_storage->select_all_policies();
    m_transient_storage.set_policies(move(policies));

    // One transaction writes everything, with one commit, and a failure writes none, rather than some.
    m_persisted_storage->saver = make<StoreSaver<TransientStorage::Policies>>(
        "HSTS policies"sv, m_persisted_storage->database, worker,
        StoreSaver<TransientStorage::Policies>::Store {
            .take_changes = [this] { return m_transient_storage.take_changes(); },
            .restore_changes = [this](auto policies) {
                for (auto const& [domain, policy] : policies)
                    m_transient_storage.restore_dirty_policy(domain, policy); },
            .next_expiry = [this] { return m_transient_storage.next_expiry(); },
            .write = [storage = &*m_persisted_storage](auto const& changes) { return storage->save(changes); },
        },
        save_delay);
    m_transient_storage.on_dirty = [saver = m_persisted_storage->saver.ptr()] { saver->did_change(); };
    // NB: What expired since the last run is still in the database.
    if (m_transient_storage.has_changes())
        m_persisted_storage->saver->did_change();
}

HSTSStore::~HSTSStore()
{
    if (!m_persisted_storage.has_value())
        return;

    m_transient_storage.on_dirty = {};
    m_persisted_storage->saver->finish();
}

// https://www.rfc-editor.org/rfc/rfc6797#section-8.1
void HSTSStore::store_policy(String const& domain, HTTP::HSTS::ParsedHSTSPolicy const& policy)
{
    // NB: The caller is responsible for ensuring this is only called for responses received over
    //     secure transport, and that the host is a domain (not an IP address).

    auto now = UnixDateTime::now();
    StoredPolicy stored_policy;

    // A max-age value of zero (i.e., "max-age=0") signals the UA to cease regarding the host as a Known HSTS Host,
    // including the includeSubDomains directive (if asserted for that HSTS Host).
    if (policy.max_age == AK::Duration::zero()) {
        stored_policy = StoredPolicy {
            .expiry = UnixDateTime::earliest(),
            .include_sub_domains = false,
            .last_observed_time = now,
        };
    } else {
        stored_policy = StoredPolicy {
            .expiry = now + policy.max_age,
            .include_sub_domains = policy.include_sub_domains,
            .last_observed_time = now,
        };
    }

    m_transient_storage.set_policy(HTTP::HSTS::canonicalize_domain_name(domain), stored_policy);
    m_transient_storage.purge_expired_policies();
}

// https://www.rfc-editor.org/rfc/rfc6797#section-8.2
bool HSTSStore::is_known_hsts_host(StringView domain)
{
    m_transient_storage.purge_expired_policies();

    // Compare the given domain name with the domain name of each of the UA's unexpired Known HSTS Hosts.
    // For each Known HSTS Host's domain name, the comparison is done with the given domain name label-by-label
    // (comparing only labels) using an ASCII case-insensitive comparison beginning with the rightmost label,
    // and continuing right-to-left.
    auto canonical = HTTP::HSTS::canonicalize_domain_name(domain);

    // Congruent Match: If a label-for-label match between a Known HSTS Host's domain name and the given domain name
    // is found -- i.e., there are no further labels to compare -- then the given domain name congruently matches
    // this Known HSTS Host.
    if (auto policy = m_transient_storage.get_policy(canonical); policy.has_value()) {
        m_transient_storage.update_last_observed_time(canonical);
        return true;
    }

    // Superdomain Match: If a label-for-label match between an entire Known HSTS Host's domain name and a right-hand
    // portion of the given domain name is found, then this Known HSTS Host's domain name is a superdomain match for
    // the given domain name. There could be multiple superdomain matches for a given domain name.
    auto remaining = canonical.bytes_as_string_view();
    while (true) {
        auto dot = remaining.find('.');
        if (!dot.has_value())
            break;
        remaining = remaining.substring_view(*dot + 1);
        if (auto policy = m_transient_storage.get_policy(remaining); policy.has_value() && policy->include_sub_domains) {
            m_transient_storage.update_last_observed_time(remaining);
            return true;
        }
    }

    // Otherwise, if no matches are found, the given domain name does not represent a Known HSTS Host.
    return false;
}

void HSTSStore::remove_policies_observed_since(UnixDateTime since)
{
    m_transient_storage.remove_policies_observed_since(since);
    if (m_persisted_storage.has_value())
        m_persisted_storage->saver->save_now();
}

void HSTSStore::TransientStorage::set_policies(Policies policies)
{
    m_policies = move(policies);
    purge_expired_policies();

    // Lookups go by the canonical name of a domain, so a policy saved under a name with a trailing dot would never
    // match. If there's an unexpired policy under the canonical name already, that one stays.
    Vector<String> names_with_trailing_dot;
    for (auto const& [domain, policy] : m_policies) {
        if (domain.bytes_as_string_view().ends_with('.'))
            names_with_trailing_dot.append(domain);
    }
    for (auto const& domain : names_with_trailing_dot) {
        auto policy = m_policies.take(domain).release_value();
        if (auto canonical = HTTP::HSTS::canonicalize_domain_name(domain); !m_policies.contains(canonical))
            set_policy(canonical, policy);

        // Saving the policy as expired has the next synchronization delete it from the database.
        policy.expiry = UnixDateTime::earliest();
        m_dirty_policies.set(domain, policy);
    }
}

void HSTSStore::TransientStorage::restore_dirty_policy(String const& domain, StoredPolicy const& policy)
{
    // A policy that changed again since it was taken is dirty already, and in its newer state.
    m_dirty_policies.ensure(domain, [&] { return policy; });
}

void HSTSStore::TransientStorage::set_policy(String const& domain, StoredPolicy const& policy)
{
    auto now = UnixDateTime::now();
    if (policy.expiry < now && !m_policies.contains(domain))
        return;

    m_policies.set(domain, policy);
    m_dirty_policies.set(domain, policy);
    if (on_dirty)
        on_dirty();
}

StoreSaver<HSTSStore::TransientStorage::Policies>::Changes HSTSStore::TransientStorage::take_changes()
{
    auto now = purge_expired_policies();
    return { .items = move(m_dirty_policies), .has_expired = exchange(m_has_expired_policies, false), .now = now };
}

Optional<UnixDateTime> HSTSStore::TransientStorage::next_expiry() const
{
    Optional<UnixDateTime> next_expiry;
    for (auto const& [domain, policy] : m_policies)
        next_expiry = min(next_expiry.value_or(policy.expiry), policy.expiry);
    return next_expiry;
}

Optional<HSTSStore::StoredPolicy const&> HSTSStore::TransientStorage::get_policy(StringView domain) const
{
    auto it = m_policies.find(domain);
    if (it == m_policies.end())
        return {};
    return it->value;
}

void HSTSStore::TransientStorage::update_last_observed_time(StringView domain)
{
    auto it = m_policies.find(domain);
    if (it == m_policies.end())
        return;

    it->value.last_observed_time = UnixDateTime::now();
    m_dirty_policies.set(it->key, it->value);
    if (on_dirty)
        on_dirty();
}

void HSTSStore::TransientStorage::remove_policies_observed_since(UnixDateTime since)
{
    for (auto& [domain, policy] : m_policies) {
        if (policy.last_observed_time >= since) {
            policy.expiry = UnixDateTime::earliest();
            m_dirty_policies.set(domain, policy);
        }
    }

    purge_expired_policies();
}

UnixDateTime HSTSStore::TransientStorage::purge_expired_policies()
{
    // A Known HSTS Host is "expired" if its cache entry has an expiry date
    // in the past. The UA MUST evict all expired Known HSTS Hosts from its
    // cache if, at any time, an expired Known HSTS Host exists in the
    // cache.
    auto now = UnixDateTime::now();
    auto is_expired = [&](auto const&, auto const& policy) { return policy.expiry < now; };
    if (m_policies.remove_all_matching(is_expired)) {
        m_has_expired_policies = true;
        if (on_dirty)
            on_dirty();
    }
    return now;
}

ErrorOr<void> HSTSStore::PersistedStorage::save(StoreSaver<TransientStorage::Policies>::Changes const& changes)
{
    bool has_expired = changes.has_expired;
    for (auto const& [domain, policy] : changes.items) {
        TRY(insert_policy(domain, policy));
        has_expired |= policy.expiry < changes.now;
    }
    if (has_expired)
        TRY(database->try_execute_statement(statements.delete_expired, {}, changes.now.milliseconds_since_epoch()));
    return {};
}

ErrorOr<void> HSTSStore::PersistedStorage::insert_policy(String const& domain, StoredPolicy const& policy)
{
    return database->try_execute_statement(statements.insert_policy, {}, domain, policy.expiry, policy.include_sub_domains, policy.last_observed_time);
}

HSTSStore::TransientStorage::Policies HSTSStore::PersistedStorage::select_all_policies()
{
    TransientStorage::Policies policies;

    database->execute_statement(statements.select_all_policies, [&](auto row) -> ErrorOr<void> {
        auto domain = database->result_column<String>(row, 0);
        StoredPolicy stored_policy {
            .expiry = database->result_column<UnixDateTime>(row, 1),
            .include_sub_domains = database->result_column<bool>(row, 2),
            .last_observed_time = database->result_column<UnixDateTime>(row, 3),
        };
        policies.set(move(domain), stored_policy);
        return {};
    });

    return policies;
}

}
