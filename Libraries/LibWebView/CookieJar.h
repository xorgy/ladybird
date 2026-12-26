/*
 * Copyright (c) 2021-2026, Tim Flynn <trflynn89@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/Optional.h>
#include <AK/OwnPtr.h>
#include <AK/String.h>
#include <AK/StringView.h>
#include <AK/Traits.h>
#include <LibDatabase/Forward.h>
#include <LibHTTP/Cookie/Cookie.h>
#include <LibRequests/CacheSizes.h>
#include <LibURL/Forward.h>
#include <LibWebCommon/Forward.h>
#include <LibWebView/BrowsingSession.h>
#include <LibWebView/Forward.h>
#include <LibWebView/StoreSaver.h>

namespace WebView {

struct CookieStorageKey {
    bool operator==(CookieStorageKey const&) const = default;

    String name;
    String domain;
    bool host_only { false };
    String path;
    Utf16String partition_key;
};

// A change of a cookie of a jar: a cookie that the jar took or removed, and why.
struct CookieChange {
    enum class Cause : u8 {
        // The cookie was set or removed by a page, a response or the browser.
        Explicit,
        // The cookie was removed as another one with its name, domain and path replaced it.
        Overwrite,
        // The cookie was removed as it expired.
        Expired,
        // The cookie was removed as an expired one with its name, domain and path replaced it.
        ExpiredOverwrite,
    };

    bool removed { false };
    Cause cause { Cause::Explicit };
};

using OnCookieChange = Function<void(HTTP::Cookie::Cookie const&, CookieChange)>;

class WEBVIEW_API CookieJar {
public:
    AK_ALLOC_WITH_KMALLOC;

    static ErrorOr<Database::MigrationOutcome> migrate_schema(Database::Database&, Database::MigrationMode = Database::MigrationMode::Apply);

    enum class PreviousSessionCookies {
        Discard,
        Restore,
        Ignore,
    };

    // With a worker, the jar writes there, and the connection belongs to it from here on.
    static ErrorOr<NonnullOwnPtr<CookieJar>> create(Database::Database&, PreviousSessionCookies = PreviousSessionCookies::Discard, Database::Worker* = nullptr, AK::Duration save_delay = default_store_save_delay);
    static NonnullOwnPtr<CookieJar> create(IsPrivate = IsPrivate::No);

    ~CookieJar();

    // A context of nothing stands for a first-party context, as for the UI process's own requests. A third-party context
    // only uses the cookies set in a third-party context under the same top-level site. See HTTP::Cookie::PartitionContext.
    String get_cookie(URL::URL const& url, HTTP::Cookie::Source source, Optional<HTTP::Cookie::PartitionContext> const&, HTTP::Cookie::SameSiteContext);
    void set_cookie(URL::URL const& url, HTTP::Cookie::ParsedCookie const& parsed_cookie, HTTP::Cookie::Source source, Optional<HTTP::Cookie::PartitionContext> const&, HTTP::Cookie::SameSiteContext);
    // Returns the cookie that the jar took, if it did not ignore it. One that expired already only removed the cookie it
    // replaced.
    Optional<HTTP::Cookie::Cookie> set_cookie_and_return_it(URL::URL const& url, HTTP::Cookie::ParsedCookie const& parsed_cookie, HTTP::Cookie::Source source, Optional<HTTP::Cookie::PartitionContext> const&, HTTP::Cookie::SameSiteContext);
    void update_cookie(HTTP::Cookie::Cookie);
    ErrorOr<void> set_cookie_from_devtools(URL::URL const&, Optional<CookieStorageKey> old_key, HTTP::Cookie::Cookie);
    bool delete_cookie(CookieStorageKey const&);
    void dump_cookies();
    Vector<HTTP::Cookie::Cookie> get_all_cookies();
    Vector<HTTP::Cookie::Cookie> get_all_cookies_webdriver(URL::URL const& url, Optional<HTTP::Cookie::PartitionContext> const& = {});
    Vector<HTTP::Cookie::Cookie> get_all_cookies_cookiestore(URL::URL const& url, Optional<HTTP::Cookie::PartitionContext> const&, HTTP::Cookie::SameSiteContext);
    Optional<HTTP::Cookie::Cookie> get_named_cookie(URL::URL const& url, StringView name);
    void expire_cookies_with_time_offset(AK::Duration);
    void delete_all_cookies(URL::URL const&);
    void expire_cookies_accessed_since(UnixDateTime since);
    Requests::CacheSizes estimate_storage_size_accessed_since(UnixDateTime since) const;

    // Calls the function with each cookie that the jar takes or removes.
    void set_on_cookie_change(OnCookieChange on_change) { m_transient_storage.set_on_cookie_change(move(on_change)); }

private:
    struct Statements {
        Database::StatementID insert_cookie { 0 };
        Database::StatementID expire_cookie { 0 };
        Database::StatementID select_cookies { 0 };
    };

    class WEBVIEW_API TransientStorage {
    public:
        using Cookies = HashMap<CookieStorageKey, HTTP::Cookie::Cookie>;

        explicit TransientStorage(IsPrivate);

        void set_cookies(Cookies);
        void set_cookie(CookieStorageKey, HTTP::Cookie::Cookie, CookieChange::Cause cause_of_removal_by_expired_cookie = CookieChange::Cause::Explicit);
        Optional<HTTP::Cookie::Cookie const&> get_cookie(CookieStorageKey const&);

        size_t size() const { return m_cookies.size(); }

        UnixDateTime purge_expired_cookies(Optional<AK::Duration> offset = {});
        void expire_and_purge_cookies_accessed_since(UnixDateTime since);

        Requests::CacheSizes estimate_storage_size_accessed_since(UnixDateTime since) const;

        StoreSaver<Cookies>::Changes take_changes();
        bool has_changes() const { return m_has_expired_cookies || !m_dirty_cookies.is_empty(); }
        Optional<UnixDateTime> next_expiry() const;
        // Called when there is something to save.
        Function<void()> on_dirty;

        void set_on_cookie_change(OnCookieChange on_change) { m_on_cookie_change = move(on_change); }
        void restore_dirty_cookie(CookieStorageKey, HTTP::Cookie::Cookie);

        template<typename Callback>
        void for_each_cookie(Callback callback)
        {
            using ReturnType = InvokeResult<Callback, HTTP::Cookie::Cookie&>;

            for (auto& it : m_cookies) {
                if constexpr (IsSame<ReturnType, IterationDecision>) {
                    if (callback(it.value) == IterationDecision::Break)
                        return;
                } else {
                    static_assert(IsSame<ReturnType, void>);
                    callback(it.value);
                }
            }
        }

    private:
        using CookieEntry = decltype(declval<Cookies>().take_all_matching(nullptr))::ValueType;
        void send_cookie_changed_notifications(ReadonlySpan<CookieEntry>, bool inform_web_view_about_changed_domains = true);

        IsPrivate m_is_private { IsPrivate::No };
        Cookies m_cookies;
        Cookies m_dirty_cookies;
        // Whether cookies expired that the database may still have.
        bool m_has_expired_cookies { false };
        OnCookieChange m_on_cookie_change;
    };

    struct WEBVIEW_API PersistedStorage {
        ErrorOr<void> insert_cookie(HTTP::Cookie::Cookie const& cookie);
        ErrorOr<void> save(StoreSaver<TransientStorage::Cookies>::Changes const&);
        ErrorOr<void> discard_previous_session_cookies_if_needed();
        TransientStorage::Cookies select_cookies();

        NonnullRefPtr<Database::Database> database;
        Statements statements;
        PreviousSessionCookies previous_session_cookies;
        OwnPtr<StoreSaver<TransientStorage::Cookies>> saver {};
    };

    CookieJar(Optional<PersistedStorage>, IsPrivate, Database::Worker*, AK::Duration save_delay);

    AK_MAKE_NONCOPYABLE(CookieJar);
    AK_MAKE_NONMOVABLE(CookieJar);

    enum class MatchingCookiesSpecMode {
        RFC6265,
        WebDriver,
    };

    Vector<HTTP::Cookie::Cookie> get_matching_cookies(URL::URL const& url, HTTP::Cookie::Source source, Utf16String const& partition_key, HTTP::Cookie::SameSiteContext, MatchingCookiesSpecMode mode = MatchingCookiesSpecMode::RFC6265);

    Optional<PersistedStorage> m_persisted_storage;
    TransientStorage m_transient_storage;
};

}

template<>
struct AK::Traits<WebView::CookieStorageKey> : public AK::DefaultTraits<WebView::CookieStorageKey> {
    static unsigned hash(WebView::CookieStorageKey const& key)
    {
        unsigned hash = 0;
        hash = pair_int_hash(hash, key.name.hash());
        hash = pair_int_hash(hash, key.domain.hash());
        hash = pair_int_hash(hash, key.host_only);
        hash = pair_int_hash(hash, key.path.hash());
        hash = pair_int_hash(hash, key.partition_key.hash());
        return hash;
    }
};
