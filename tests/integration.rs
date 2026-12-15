use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;

use tempfile::TempDir;
use xxhash_rust::xxh3::xxh3_64;

use faggio::lang::java::JavaSupport;
use faggio::lang::xml::XmlSupport;
use faggio::store;
use faggio::{
    canonical_root, generate_session_token, generate_skeletons, generate_skeletons_with_telemetry,
    handle_http_request, index_repository, load_telemetry_summary, query_events, read_symbol,
    repo_hash, search_symbols, serve_mcp, trace_impact, walk_repo, CacheStore, FaggioError,
    HttpRequest, LanguageRegistry, LanguageSupport, TraceDirection, WalkOptions,
};

#[test]
fn concurrent_registry_updates_preserve_all_repos_without_lost_updates() {
    let cache_dir = TempDir::new().expect("create cache temp dir");
    let repos_dir = TempDir::new().expect("create repos temp dir");

    let repo_count = 12usize;
    let mut repo_paths = Vec::with_capacity(repo_count);
    for i in 0..repo_count {
        let p = repos_dir.path().join(format!("repo_{i}"));
        fs::create_dir_all(p.join(".git")).expect("create .git");
        repo_paths.push(p);
    }

    let store = Arc::new(CacheStore::with_base_dir(cache_dir.path()));
    let barrier = Arc::new(Barrier::new(repo_count));

    let mut handles = Vec::with_capacity(repo_count);
    for (i, path) in repo_paths.into_iter().enumerate() {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let reg = store.register_or_get(&path).expect("register_or_get");
            let updated = store
                .update_stats(&reg.repo_hash, i + 1, &[format!("gen_{i}")])
                .expect("update_stats");
            (reg.repo_hash, updated)
        }));
    }

    let mut expected = Vec::with_capacity(repo_count);
    for h in handles {
        expected.push(h.join().expect("thread join"));
    }

    let listed = store.list_repos().expect("list_repos");
    assert_eq!(listed.len(), repo_count);

    for (idx, (hash, updated)) in expected.into_iter().enumerate() {
        let found = listed
            .iter()
            .find(|r| r.repo_hash == hash)
            .expect("registered repo present");
        assert_eq!(found.file_count, idx + 1);
        assert_eq!(found.custom_ignores, vec![format!("gen_{idx}")]);
        assert_eq!(found.file_count, updated.file_count);
    }

    // `registry.lock` must never be unlinked.
    assert!(store.lock_path().exists());
    assert!(store.registry_path().exists());
}

#[test]
fn update_stats_returns_repo_not_registered_for_unknown_hash() {
    let cache_dir = TempDir::new().expect("cache dir");
    let store = CacheStore::with_base_dir(cache_dir.path());
    let err = store
        .update_stats("0123456789abcdef", 5, &[])
        .expect_err("expected RepoNotRegistered");
    assert!(matches!(err, FaggioError::RepoNotRegistered(ref h) if h == "0123456789abcdef"));
}

#[test]
fn walker_skips_ignored_dirs_and_gitignore_and_streams_xxh3_accurately() {
    let repo_dir = TempDir::new().expect("repo dir");
    let root = repo_dir.path();
    fs::create_dir_all(root.join(".git")).expect(".git");

    // .gitignore rules + git metadata files that must be skipped
    fs::write(root.join(".gitignore"), "ignored_dir/\n*.ignored.java\n").expect("write .gitignore");
    fs::write(root.join(".gitattributes"), "* text=auto\n").expect("write .gitattributes");
    fs::write(root.join(".gitmodules"), "").expect("write .gitmodules");

    // Ignored directories
    for dir in [
        "build",
        "gradle",
        ".gradle",
        "target",
        "out",
        "bin",
        ".idea",
        ".settings",
        ".vscode",
        "node_modules",
        "ignored_dir",
        "custom_gen",
    ] {
        let d = root.join(dir);
        fs::create_dir_all(&d).expect("create ignored dir");
        fs::write(d.join("SkipMe.java"), "class SkipMe {}").expect("write ignored java");
    }

    // .gitignore file pattern
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::write(
        root.join("src").join("Secret.ignored.java"),
        "class Secret {}",
    )
    .expect("write gitignored file");

    // Unsupported extension must be filtered out
    fs::write(root.join("src").join("notes.txt"), "hello").expect("write txt");

    // Supported files (including one > 150 KB to exercise multi-chunk 64 KB streaming)
    let small_java = b"package com.example;\npublic class Main { void run() {} }\n";
    fs::write(root.join("src").join("Main.java"), small_java).expect("write Main.java");

    let large_xml_body = "  <bean id=\"b\" class=\"com.example.Bean\"/>\n".repeat(4000);
    let large_xml = format!("<beans>\n{large_xml_body}</beans>\n");
    fs::write(root.join("pom.xml"), large_xml.as_bytes()).expect("write pom.xml");

    let registry = LanguageRegistry::default();
    let summary = walk_repo(
        root,
        &WalkOptions {
            custom_ignores: vec!["custom_gen".to_string()],
            threads: Some(2),
        },
        &registry,
    )
    .expect("walk_repo");

    let rel_paths: Vec<&str> = summary.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(rel_paths, vec!["pom.xml", "src/Main.java"]);

    let pom = &summary.files[0];
    assert_eq!(pom.language, "xml");
    assert_eq!(pom.size_bytes, large_xml.len() as u64);
    assert_eq!(pom.xxh3_64, xxh3_64(large_xml.as_bytes()));

    let main_java = &summary.files[1];
    assert_eq!(main_java.language, "java");
    assert_eq!(main_java.size_bytes, small_java.len() as u64);
    assert_eq!(main_java.xxh3_64, xxh3_64(small_java));

    assert_eq!(summary.per_language_counts.get("java"), Some(&1));
    assert_eq!(summary.per_language_counts.get("xml"), Some(&1));
}

#[test]
fn java_skeleton_strips_bodies_handles_crlf_records_static_and_errors() {
    let java = JavaSupport;

    // Multi-method class with CRLF line endings, annotations, Javadoc, static block,
    // instance initializer, constructor, record compact constructor, and fields.
    let src_lf = r#"package com.acme.demo;

import java.util.List;
import java.util.Objects;

/**
 * Service Javadoc preserved.
 */
@Deprecated
public class OrderService {
    private static final int DEFAULT_LIMIT = 100;
    private final String serviceName;

    static {
        System.setProperty("acme.init", "true");
        int warmup = 0;
        for (int i = 0; i < 10; i++) {
            warmup += i;
        }
    }

    {
        int instanceCheck = 42;
        if (instanceCheck < 0) {
            throw new IllegalStateException("unreachable");
        }
    }

    public OrderService(String serviceName) {
        super();
        this.serviceName = Objects.requireNonNull(serviceName);
        if (this.serviceName.isBlank()) {
            throw new IllegalArgumentException("blank name");
        }
    }

    @Override
    public int processBatch(List<String> items, int multiplier) {
        int total = 0;
        for (String item : items) {
            if (item != null && !item.isEmpty()) {
                String trimmed = item.trim();
                int len = trimmed.length();
                int weight = trimmed.startsWith("PRIORITY:") ? 2 : 1;
                total += len * multiplier * weight;
            }
        }
        return Math.min(total, DEFAULT_LIMIT);
    }

    public String formatSummary(String prefix, int count, boolean uppercase) {
        StringBuilder sb = new StringBuilder();
        sb.append(prefix).append(":").append(count);
        sb.append(" [service=").append(this.serviceName).append("]");
        String rendered = sb.toString();
        if (uppercase) {
            return rendered.toUpperCase();
        }
        return rendered.trim();
    }

    public void validateInputs(String a, String b, String c) {
        if (a == null || b == null || c == null) {
            throw new IllegalArgumentException("null arg");
        }
        if (a.equals(b) || b.equals(c) || a.equals(c)) {
            throw new IllegalArgumentException("duplicate args");
        }
        for (int i = 0; i < 5; i++) {
            String candidate = a + "-" + b + "-" + c + "-" + i;
            if (candidate.length() > 128) {
                throw new IllegalArgumentException("candidate too long: " + candidate);
            }
        }
    }

    public record Point(int x, int y) {
        public Point {
            if (x < 0 || y < 0) {
                throw new IllegalArgumentException("negative coordinate");
            }
            x = Math.min(x, 1000);
            y = Math.min(y, 1000);
        }
    }
}
"#;

    let src_crlf = src_lf.replace('\n', "\r\n");
    let res = java
        .skeletonize("src/main/java/com/acme/demo/OrderService.java", src_crlf.as_bytes())
        .expect("skeletonize java");

    assert!(!res.has_parse_errors);
    assert_eq!(res.language, "java");
    assert_eq!(res.est_raw_tokens, res.raw_bytes / 4);
    assert_eq!(res.est_skeleton_tokens, res.skeleton_bytes / 4);
    assert!(
        res.reduction_pct > 70.0,
        "expected >70% reduction, got {:.2}%:\n{}",
        res.reduction_pct,
        res.skeleton_text
    );

    let sk = &res.skeleton_text;
    // Preserved elements
    assert!(sk.contains("package com.acme.demo;"));
    assert!(sk.contains("import java.util.List;"));
    assert!(sk.contains("Service Javadoc preserved."));
    assert!(sk.contains("@Deprecated"));
    assert!(sk.contains("private static final int DEFAULT_LIMIT = 100;"));
    assert!(sk.contains("public OrderService(String serviceName) { ... }"));
    assert!(sk.contains("static { ... }"));
    assert!(sk.contains("    { ... }"));
    assert!(sk.contains("public int processBatch(List<String> items, int multiplier) { ... }"));
    assert!(sk.contains("public record Point(int x, int y)"));
    assert!(sk.contains("public Point { ... }"));
    // Stripped body internals
    assert!(!sk.contains("System.setProperty"));
    assert!(!sk.contains("instanceCheck"));
    assert!(!sk.contains("requireNonNull"));
    assert!(!sk.contains("StringBuilder"));
    assert!(!sk.contains("negative coordinate"));
    // Preserved CRLF outside replaced blocks
    assert!(sk.contains("\r\n"));

    // Broken Java syntax: sets has_parse_errors = true while still returning partial skeleton
    let broken_src = br#"
package com.acme.broken;
public class Broken {
    public int validMethod(int a) {
        int b = a + 10;
        return b * 2;
    }
    public void brokenMethod( {
        int x = ;
    }
}
"#;
    let broken_res = java
        .skeletonize("src/Broken.java", broken_src)
        .expect("partial skeleton on broken Java");
    assert!(broken_res.has_parse_errors);
    assert!(broken_res
        .skeleton_text
        .contains("public int validMethod(int a) { ... }"));
    assert!(!broken_res.skeleton_text.contains("return b * 2;"));

    let invalid_utf8 = &[0xff, 0xfe, 0x00];
    let utf8_err = java
        .skeletonize("BadUtf8.java", invalid_utf8)
        .expect_err("expected InvalidUtf8");
    assert!(matches!(utf8_err, FaggioError::InvalidUtf8(_)));
}

#[test]
fn xml_skeleton_compresses_and_preserves_routing_attributes() {
    let xml = XmlSupport;
    let raw_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Extensive license header and configuration notes -->
<web-app xmlns="http://xmlns.jcp.org/xml/ns/javaee"
         xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
         xsi:schemaLocation="http://xmlns.jcp.org/xml/ns/javaee http://xmlns.jcp.org/xml/ns/javaee/web-app_4_0.xsd"
         version="4.0"
         metadata-complete="true">
    <servlet id="api-servlet" name="ApiServlet" servlet-name="api" servlet-class="com.acme.web.ApiServlet">
        <description>
            This servlet handles all REST API traffic across multiple downstream microservices
            and applies detailed request auditing, payload validation, and rate limiting.
        </description>
        <init-param name="timeoutMs" type="integer" ignored-attr="very-long-ignored-attribute-value">
            <param-value>30000</param-value>
        </init-param>
    </servlet>
    <servlet-mapping id="api-map" name="ApiMapping" url-pattern="/api/v1/*" path="/api/v1">
        <bean id="apiHandler" name="apiHandlerBean" class="com.acme.web.ApiHandler" ref="auditService">
            <script><![CDATA[
                function route(req) {
                    return req.path.startsWith("/api/v1");
                }
            ]]></script>
        </bean>
    </servlet-mapping>
</web-app>
"#;

    let res = xml
        .skeletonize("src/main/webapp/WEB-INF/web.xml", raw_xml.as_bytes())
        .expect("skeletonize xml");

    assert!(!res.has_parse_errors);
    assert_eq!(res.language, "xml");
    assert!(res.skeleton_bytes < res.raw_bytes);
    assert!(res.reduction_pct > 30.0);

    let sk = &res.skeleton_text;
    assert!(sk.contains("<web-app>"));
    assert!(sk.contains("id=\"api-servlet\""));
    assert!(sk.contains("name=\"ApiServlet\""));
    assert!(sk.contains("servlet-name=\"api\""));
    assert!(sk.contains("servlet-class=\"com.acme.web.ApiServlet\""));
    assert!(sk.contains("url-pattern=\"/api/v1/*\""));
    assert!(sk.contains("path=\"/api/v1\""));
    assert!(sk.contains("class=\"com.acme.web.ApiHandler\""));
    assert!(sk.contains("ref=\"auditService\""));
    assert!(sk.contains("<description>...</description>"));
    assert!(sk.contains("<script>...</script>"));
    assert!(!sk.contains("schemaLocation"));
    assert!(!sk.contains("ignored-attr"));
    assert!(!sk.contains("Extensive license header"));

    // Malformed XML sets has_parse_errors = true
    let bad_xml = b"<root><child id=\"1\">text</wrong></root>";
    let bad_res = xml
        .skeletonize("bad.xml", bad_xml)
        .expect("malformed xml still returns result");
    assert!(bad_res.has_parse_errors);

    let unclosed_xml = b"<root><child id=\"2\">hello";
    let unclosed_res = xml
        .skeletonize("unclosed.xml", unclosed_xml)
        .expect("unclosed xml still returns partial skeleton");
    assert!(unclosed_res.has_parse_errors);

    let invalid_utf8 = &[0xff, 0xfe, 0x00];
    let utf8_err = xml
        .skeletonize("bad_utf8.xml", invalid_utf8)
        .expect_err("expected InvalidUtf8");
    assert!(matches!(utf8_err, FaggioError::InvalidUtf8(_)));
}

#[test]
fn end_to_end_index_and_skeleton_reports_and_registry_isolation() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    fs::create_dir_all(repo_dir.path().join(".git")).expect(".git");
    fs::create_dir_all(repo_dir.path().join("src")).expect("src");
    fs::create_dir_all(repo_dir.path().join("generated")).expect("generated");

    fs::write(
        repo_dir.path().join("src").join("Demo.java"),
        "public class Demo {\n    public int add(int a, int b) {\n        return a + b;\n    }\n}\n",
    )
    .expect("write Demo.java");
    fs::write(
        repo_dir.path().join("generated").join("Gen.java"),
        "public class Gen {}\n",
    )
    .expect("write Gen.java");
    fs::write(
        repo_dir.path().join("beans.xml"),
        "<beans><bean id=\"demo\" class=\"Demo\"/></beans>\n",
    )
    .expect("write beans.xml");

    let store = CacheStore::with_base_dir(cache_dir.path());
    let registry = LanguageRegistry::default();

    let report = index_repository(
        &store,
        repo_dir.path(),
        &["generated".to_string()],
        false,
    )
    .expect("index_repository");

    let expected_root = canonical_root(repo_dir.path()).expect("canonical_root");
    assert_eq!(report.repo.repo_hash, repo_hash(&expected_root));
    assert_eq!(report.file_count, 2);
    assert_eq!(report.per_language_counts.get("java"), Some(&1));
    assert_eq!(report.per_language_counts.get("xml"), Some(&1));

    let skel_report = generate_skeletons(repo_dir.path(), &registry).expect("generate_skeletons");
    // Notice `generate_skeletons` on directory respects default ignores; `generated` isn't a default ignore,
    // so both Demo.java, Gen.java, and beans.xml are skeletonized unless ignored by .gitignore/default.
    let paths: HashSet<&str> = skel_report
        .files
        .iter()
        .map(|f| f.rel_path.as_str())
        .collect();
    assert!(paths.contains("beans.xml"));
    assert!(paths.contains("src/Demo.java"));
}

fn run_git_cmd(repo: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd.output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn build_sample_payment_project(root: &Path, use_crlf: bool) {
    let nl = if use_crlf { "\r\n" } else { "\n" };
    fs::create_dir_all(root.join("src/com/acme/payment")).expect("payment dir");
    fs::create_dir_all(root.join("src/com/acme/web")).expect("web dir");
    fs::create_dir_all(root.join("web/WEB-INF")).expect("WEB-INF dir");

    let iface_src = [
        "package com.acme.payment;",
        "",
        "public interface PaymentInterface {",
        "    boolean charge(String accountId, int cents);",
        "}",
        "",
    ]
    .join(nl);
    fs::write(
        root.join("src/com/acme/payment/PaymentInterface.java"),
        iface_src,
    )
    .expect("write PaymentInterface.java");

    let base_src = [
        "package com.acme.payment;",
        "",
        "public abstract class BasePayment {",
        "    protected void audit(String msg) {",
        "        System.out.println(msg);",
        "    }",
        "}",
        "",
    ]
    .join(nl);
    fs::write(root.join("src/com/acme/payment/BasePayment.java"), base_src)
        .expect("write BasePayment.java");

    // StripePayment extends BasePayment, implements PaymentInterface, and has recursive retry call
    let stripe_src = [
        "package com.acme.payment;",
        "",
        "public class StripePayment extends BasePayment implements PaymentInterface {",
        "    private String apiKey;",
        "",
        "    @Override",
        "    public boolean charge(String accountId, int cents) {",
        "        audit(accountId);",
        "        if (cents <= 0) {",
        "            return this.charge(accountId, 1);",
        "        }",
        "        return true;",
        "    }",
        "}",
        "",
    ]
    .join(nl);
    fs::write(
        root.join("src/com/acme/payment/StripePayment.java"),
        stripe_src,
    )
    .expect("write StripePayment.java");

    let servlet_src = [
        "package com.acme.web;",
        "",
        "import com.acme.payment.PaymentInterface;",
        "",
        "public class ChargeServlet {",
        "    private PaymentInterface gateway;",
        "",
        "    public void doPost(String accountId, int cents) {",
        "        gateway.charge(accountId, cents);",
        "        helperLog();",
        "    }",
        "",
        "    private void helperLog() {",
        "        unknownExternalCall();",
        "    }",
        "}",
        "",
    ]
    .join(nl);
    fs::write(root.join("src/com/acme/web/ChargeServlet.java"), servlet_src)
        .expect("write ChargeServlet.java");

    let web_xml = [
        "<web-app>",
        "    <listener>",
        "        <listener-class>com.acme.web.StartupListener</listener-class>",
        "    </listener>",
        "    <filter>",
        "        <filter-name>AuthFilter</filter-name>",
        "        <filter-class>com.acme.web.AuthFilter</filter-class>",
        "    </filter>",
        "    <filter-mapping>",
        "        <filter-name>AuthFilter</filter-name>",
        "        <url-pattern>/api/*</url-pattern>",
        "    </filter-mapping>",
        "    <servlet>",
        "        <servlet-name>ChargeServlet</servlet-name>",
        "        <servlet-class>com.acme.web.ChargeServlet</servlet-class>",
        "    </servlet>",
        "    <servlet-mapping>",
        "        <servlet-name>ChargeServlet</servlet-name>",
        "        <url-pattern>/charge</url-pattern>",
        "    </servlet-mapping>",
        "</web-app>",
        "",
    ]
    .join(nl);
    fs::write(root.join("web/WEB-INF/web.xml"), web_xml).expect("write web.xml");
}

#[test]
fn full_index_extracts_java_and_web_xml_graph_symbols_and_edges() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    fs::create_dir_all(repo_dir.path().join(".git")).expect(".git");
    build_sample_payment_project(repo_dir.path(), false);

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let report = index_repository(&store_handle, repo_dir.path(), &[], true).expect("full index");

    assert_eq!(report.mode, "full");
    assert_eq!(report.file_count, 5);
    assert_eq!(report.files_parsed, 5);
    assert!(report.total_symbols >= 12);
    assert!(report.total_edges >= 7);

    let conn = store::open_db(&report.repo.db_path).expect("open db");

    // Check extracted symbols
    let hits = search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "StripePayment",
        Some("class"),
        10,
    )
    .expect("search class");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].fqn, "com.acme.payment.StripePayment");

    let endpoint_hits = search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "/charge",
        Some("xml_endpoint"),
        10,
    )
    .expect("search endpoint");
    assert_eq!(endpoint_hits.len(), 1);
    assert_eq!(endpoint_hits[0].fqn, "web.xml:ChargeServlet:/charge");

    // Check EXTENDS, IMPLEMENTS, FIELD_TYPE, CALLS, and XML_MAPS_TO edges in SQLite
    let edge_exists = |src_fqn: &str, target_ref: &str, edge_type: &str, min_conf: i32| -> bool {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM edges e
                 JOIN symbols s ON s.id = e.source_id
                 WHERE s.fqn = ?1 AND e.target_ref = ?2 AND e.edge_type = ?3 AND e.confidence >= ?4",
                rusqlite::params![src_fqn, target_ref, edge_type, min_conf],
                |r| r.get(0),
            )
            .expect("edge query");
        count > 0
    };

    assert!(edge_exists(
        "com.acme.payment.StripePayment",
        "com.acme.payment.BasePayment",
        "EXTENDS",
        100
    ));
    assert!(edge_exists(
        "com.acme.payment.StripePayment",
        "com.acme.payment.PaymentInterface",
        "IMPLEMENTS",
        100
    ));
    assert!(edge_exists(
        "com.acme.web.ChargeServlet.gateway",
        "com.acme.payment.PaymentInterface",
        "FIELD_TYPE",
        100
    ));
    assert!(edge_exists(
        "com.acme.web.ChargeServlet.doPost",
        "com.acme.payment.PaymentInterface.charge",
        "CALLS",
        100
    ));
    assert!(edge_exists(
        "com.acme.web.ChargeServlet.helperLog",
        "unknownExternalCall",
        "CALLS",
        70
    ));
    assert!(edge_exists(
        "web.xml:ChargeServlet:/charge",
        "com.acme.web.ChargeServlet",
        "XML_MAPS_TO",
        100
    ));
    assert!(edge_exists(
        "web.xml:AuthFilter:/api/*",
        "com.acme.web.AuthFilter",
        "XML_MAPS_TO",
        100
    ));
    assert!(edge_exists(
        "web.xml:listener:com.acme.web.StartupListener",
        "com.acme.web.StartupListener",
        "XML_MAPS_TO",
        100
    ));
}

#[test]
fn incremental_update_git_diff_and_non_git_hash_diff_keep_fts5_clean() {
    // 1. Git commit incremental diff path
    let git_cache = TempDir::new().expect("git cache");
    let git_repo = TempDir::new().expect("git repo");
    let gp = git_repo.path();

    run_git_cmd(gp, &["init"]);
    run_git_cmd(gp, &["config", "user.email", "test@example.com"]);
    run_git_cmd(gp, &["config", "user.name", "Test User"]);

    fs::create_dir_all(gp.join("src")).expect("src");
    fs::write(
        gp.join("src/Alpha.java"),
        "package demo;\npublic class Alpha { public void oldAlpha() {} }\n",
    )
    .expect("Alpha");
    fs::write(
        gp.join("src/Beta.java"),
        "package demo;\npublic class Beta { public void keepBeta() {} }\n",
    )
    .expect("Beta");
    fs::write(
        gp.join("src/Gamma.java"),
        "package demo;\npublic class Gamma { public void removeGamma() {} }\n",
    )
    .expect("Gamma");
    run_git_cmd(gp, &["add", "."]);
    run_git_cmd(gp, &["commit", "-m", "initial"]);

    let git_store = CacheStore::with_base_dir(git_cache.path());
    let first = index_repository(&git_store, gp, &[], false).expect("initial git index");
    assert_eq!(first.mode, "hash_diff");
    assert_eq!(first.files_parsed, 3);

    // Modify 1 file (Alpha), add 1 file (Delta), delete 1 file (Gamma)
    fs::write(
        gp.join("src/Alpha.java"),
        "package demo;\npublic class Alpha { public void freshAlpha() {} }\n",
    )
    .expect("modify Alpha");
    fs::write(
        gp.join("src/Delta.java"),
        "package demo;\npublic class Delta { public void addedDelta() {} }\n",
    )
    .expect("add Delta");
    fs::remove_file(gp.join("src/Gamma.java")).expect("delete Gamma");
    run_git_cmd(gp, &["add", "-A"]);
    run_git_cmd(gp, &["commit", "-m", "modify add delete"]);

    let inc_git = index_repository(&git_store, gp, &[], false).expect("incremental git_diff");
    assert_eq!(inc_git.mode, "git_diff");
    assert_eq!(inc_git.files_parsed, 2);
    assert_eq!(inc_git.files_deleted, 1);
    assert_eq!(inc_git.files_unchanged, 1);
    assert_eq!(inc_git.file_count, 3);

    assert!(search_symbols(
        &inc_git.repo.root_path,
        &inc_git.repo.db_path,
        &[],
        "removeGamma",
        None,
        10,
    )
    .expect("search deleted")
    .is_empty());
    assert!(search_symbols(
        &inc_git.repo.root_path,
        &inc_git.repo.db_path,
        &[],
        "oldAlpha",
        None,
        10,
    )
    .expect("search oldAlpha")
    .is_empty());
    assert_eq!(
        search_symbols(
            &inc_git.repo.root_path,
            &inc_git.repo.db_path,
            &[],
            "freshAlpha",
            None,
            10,
        )
        .expect("search freshAlpha")
        .len(),
        1
    );
    assert_eq!(
        search_symbols(
            &inc_git.repo.root_path,
            &inc_git.repo.db_path,
            &[],
            "addedDelta",
            None,
            10,
        )
        .expect("search addedDelta")
        .len(),
        1
    );

    // Verify zero orphan rows in symbols / edges / symbols_fts
    let conn = store::open_db(&inc_git.repo.db_path).expect("open git db");
    let orphan_syms: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols WHERE file_id NOT IN (SELECT id FROM files)",
            [],
            |r| r.get(0),
        )
        .expect("orphan symbols");
    let sym_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))
        .expect("sym count");
    let fts_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM symbols_fts", [], |r| r.get(0))
        .expect("fts count");
    assert_eq!(orphan_syms, 0);
    assert_eq!(fts_count, sym_count);

    // 2. Non-git xxhash incremental diff path
    let hash_cache = TempDir::new().expect("hash cache");
    let hash_repo = TempDir::new().expect("hash repo");
    let hp = hash_repo.path();
    fs::create_dir_all(hp.join("src")).expect("src");
    fs::write(
        hp.join("src/Alpha.java"),
        "package demo;\npublic class Alpha { public void oldAlpha() {} }\n",
    )
    .expect("Alpha");
    fs::write(
        hp.join("src/Beta.java"),
        "package demo;\npublic class Beta { public void keepBeta() {} }\n",
    )
    .expect("Beta");
    fs::write(
        hp.join("src/Gamma.java"),
        "package demo;\npublic class Gamma { public void removeGamma() {} }\n",
    )
    .expect("Gamma");

    let hash_store = CacheStore::with_base_dir(hash_cache.path());
    let h_first = index_repository(&hash_store, hp, &[], false).expect("first hash index");
    assert_eq!(h_first.mode, "hash_diff");
    assert_eq!(h_first.files_parsed, 3);

    fs::write(
        hp.join("src/Alpha.java"),
        "package demo;\npublic class Alpha { public void freshAlpha() {} }\n",
    )
    .expect("modify Alpha");
    fs::write(
        hp.join("src/Delta.java"),
        "package demo;\npublic class Delta { public void addedDelta() {} }\n",
    )
    .expect("add Delta");
    fs::remove_file(hp.join("src/Gamma.java")).expect("delete Gamma");

    let h_inc = index_repository(&hash_store, hp, &[], false).expect("inc hash_diff");
    assert_eq!(h_inc.mode, "hash_diff");
    assert_eq!(h_inc.files_parsed, 2);
    assert_eq!(h_inc.files_deleted, 1);
    assert_eq!(h_inc.files_unchanged, 1);
    assert_eq!(h_inc.file_count, 3);

    assert!(search_symbols(
        &h_inc.repo.root_path,
        &h_inc.repo.db_path,
        &[],
        "removeGamma",
        None,
        10,
    )
    .expect("search deleted")
    .is_empty());
    assert!(search_symbols(
        &h_inc.repo.root_path,
        &h_inc.repo.db_path,
        &[],
        "oldAlpha",
        None,
        10,
    )
    .expect("search oldAlpha")
    .is_empty());
    assert_eq!(
        search_symbols(
            &h_inc.repo.root_path,
            &h_inc.repo.db_path,
            &[],
            "addedDelta",
            None,
            10,
        )
        .expect("search addedDelta")
        .len(),
        1
    );
}

#[test]
fn read_symbol_slices_exact_crlf_bytes_and_attaches_callees() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    fs::create_dir_all(repo_dir.path().join(".git")).expect(".git");
    build_sample_payment_project(repo_dir.path(), true);

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let report = index_repository(&store_handle, repo_dir.path(), &[], false).expect("index crlf");

    let slices = read_symbol(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "com.acme.web.ChargeServlet.doPost",
        true,
    )
    .expect("read_symbol");
    assert_eq!(slices.len(), 1);

    let slice = &slices[0];
    assert!(slice.source_text.contains("\r\n"));
    assert!(slice
        .source_text
        .starts_with("public void doPost(String accountId, int cents) {"));
    assert!(slice.source_text.ends_with('}'));
    assert_eq!(
        slice.source_text.len(),
        slice.end_byte - slice.start_byte
    );

    // Outgoing callees should include resolved PaymentInterface.charge signature and helperLog
    let charge_callee = slice
        .callees
        .iter()
        .find(|c| c.target_ref == "com.acme.payment.PaymentInterface.charge")
        .expect("charge callee present");
    assert_eq!(charge_callee.edge_type, "CALLS");
    assert_eq!(charge_callee.confidence, 100);
    assert_eq!(
        charge_callee.signature.as_deref(),
        Some("boolean charge(String accountId, int cents)")
    );

    let helper_callee = slice
        .callees
        .iter()
        .find(|c| c.target_ref == "com.acme.web.ChargeServlet.helperLog")
        .expect("helperLog callee present");
    assert_eq!(
        helper_callee.signature.as_deref(),
        Some("private void helperLog()")
    );

    // Also test xml_endpoint slice with XML_MAPS_TO callee signature
    let xml_slices = read_symbol(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "/charge",
        true,
    )
    .expect("read_symbol xml");
    assert_eq!(xml_slices.len(), 1);
    assert!(xml_slices[0].source_text.contains("<url-pattern>/charge</url-pattern>"));
    assert!(xml_slices[0].callees.iter().any(|c| {
        c.edge_type == "XML_MAPS_TO"
            && c.target_ref == "com.acme.web.ChargeServlet"
            && c.signature.as_deref() == Some("public class ChargeServlet")
    }));
}

#[test]
fn trace_impact_traverses_xml_calls_implements_without_cycle_loops() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    fs::create_dir_all(repo_dir.path().join(".git")).expect(".git");
    build_sample_payment_project(repo_dir.path(), false);

    // Add a mutual recursion class to ensure cycle prevention covers A -> B -> A too
    fs::write(
        repo_dir.path().join("src/com/acme/web/CycleProbe.java"),
        r#"package com.acme.web;

public class CycleProbe {
    public void ping(CycleProbe other) {
        other.pong(this);
    }

    public void pong(CycleProbe other) {
        other.ping(this);
    }
}
"#,
    )
    .expect("write CycleProbe.java");

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let report = index_repository(&store_handle, repo_dir.path(), &[], false).expect("index");

    // Downstream trace from web.xml `/charge` endpoint across XML_MAPS_TO -> CALLS -> IMPLEMENTS
    let down = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "/charge",
        TraceDirection::Down,
        4,
    )
    .expect("trace down");

    assert!(down.iter().any(|h| {
        h.hop == 1
            && h.edge_type == "XML_MAPS_TO"
            && h.target_fqn == "com.acme.web.ChargeServlet.doPost"
    }));
    assert!(down.iter().any(|h| {
        h.hop == 2
            && h.edge_type == "CALLS"
            && h.source_fqn == "com.acme.web.ChargeServlet.doPost"
            && h.target_fqn == "com.acme.payment.PaymentInterface.charge"
    }));
    assert!(down.iter().any(|h| {
        h.hop == 3
            && h.edge_type == "IMPLEMENTS"
            && h.source_fqn == "com.acme.payment.PaymentInterface.charge"
            && h.target_fqn == "com.acme.payment.StripePayment.charge"
    }));

    // Upstream trace from StripePayment.charge back up to `/charge`
    let up = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "com.acme.payment.StripePayment.charge",
        TraceDirection::Up,
        4,
    )
    .expect("trace up");
    assert!(up.iter().any(|h| {
        h.hop == 1
            && h.edge_type == "IMPLEMENTS"
            && h.target_fqn == "com.acme.payment.PaymentInterface.charge"
    }));
    assert!(up.iter().any(|h| {
        h.hop == 2
            && h.edge_type == "CALLS"
            && h.target_fqn == "com.acme.web.ChargeServlet.doPost"
    }));
    assert!(up.iter().any(|h| {
        h.hop == 3
            && h.edge_type == "XML_MAPS_TO"
            && h.target_fqn == "web.xml:ChargeServlet:/charge"
    }));

    // Mutual recursion (ping -> pong -> ping) must terminate cleanly within bounded hops
    let cycle = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "com.acme.web.CycleProbe.ping",
        TraceDirection::Both,
        5,
    )
    .expect("trace cycle");
    assert!(cycle
        .iter()
        .any(|h| h.target_fqn == "com.acme.web.CycleProbe.pong"));
    assert!(cycle.iter().all(|h| h.hop <= 5));
}

fn init_git_repo_and_commit(root: &Path, msg: &str) {
    run_git_cmd(root, &["init"]);
    run_git_cmd(root, &["config", "user.email", "test@example.com"]);
    run_git_cmd(root, &["config", "user.name", "Test User"]);
    run_git_cmd(root, &["add", "."]);
    run_git_cmd(root, &["commit", "-m", msg]);
}

#[test]
fn uncommitted_method_edit_shadows_sqlite_across_search_symbol_and_trace() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    let root = repo_dir.path();

    build_sample_payment_project(root, false);
    fs::create_dir_all(root.join("src/com/acme/audit")).expect("audit dir");
    fs::write(
        root.join("src/com/acme/audit/AuditService.java"),
        "package com.acme.audit;\n\npublic class AuditService {\n    public void recordAudit(String id) {\n        System.out.println(id);\n    }\n}\n",
    )
    .expect("write AuditService.java");

    init_git_repo_and_commit(root, "initial commit");

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let report = index_repository(&store_handle, root, &[], false).expect("initial index");

    let conn = store::open_db(&report.repo.db_path).expect("open db");
    let baseline_sha = store::get_meta(&conn, "last_indexed_sha")
        .expect("read meta")
        .expect("sha present");

    // Uncommitted working-tree edit: rename doPost -> handleChargeRequest and add call to AuditService
    fs::write(
        root.join("src/com/acme/web/ChargeServlet.java"),
        r#"package com.acme.web;

import com.acme.audit.AuditService;
import com.acme.payment.PaymentInterface;

public class ChargeServlet {
    private PaymentInterface gateway;
    private AuditService audit;

    public void handleChargeRequest(String accountId, int cents, boolean retry) {
        audit.recordAudit(accountId);
        gateway.charge(accountId, cents);
    }
}
"#,
    )
    .expect("modify ChargeServlet.java");

    // 1. search_symbols sees dirty method and hides stale doPost
    let dirty_hits = search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &report.repo.custom_ignores,
        "handleChargeRequest",
        Some("method"),
        10,
    )
    .expect("search handleChargeRequest");
    assert_eq!(dirty_hits.len(), 1);
    assert!(dirty_hits[0].is_dirty);
    assert_eq!(
        dirty_hits[0].fqn,
        "com.acme.web.ChargeServlet.handleChargeRequest"
    );
    assert!(dirty_hits[0].signature.contains("boolean retry"));

    let stale_hits = search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &report.repo.custom_ignores,
        "doPost",
        None,
        10,
    )
    .expect("search stale doPost");
    assert!(stale_hits.is_empty());

    // 2. read_symbol slices uncommitted bytes and resolves callee signatures across clean/dirty boundary
    let slices = read_symbol(
        &report.repo.root_path,
        &report.repo.db_path,
        &report.repo.custom_ignores,
        "com.acme.web.ChargeServlet.handleChargeRequest",
        true,
    )
    .expect("read dirty symbol");
    assert_eq!(slices.len(), 1);
    assert!(slices[0].is_dirty);
    assert!(slices[0].source_text.contains("audit.recordAudit(accountId);"));
    assert!(slices[0].callees.iter().any(|c| {
        c.target_ref == "com.acme.audit.AuditService.recordAudit"
            && c.signature.as_deref() == Some("public void recordAudit(String id)")
    }));

    assert!(read_symbol(
        &report.repo.root_path,
        &report.repo.db_path,
        &report.repo.custom_ignores,
        "com.acme.web.ChargeServlet.doPost",
        false,
    )
    .expect("read shadowed doPost")
    .is_empty());

    // 3. trace_impact bridges clean web.xml -> dirty ChargeServlet -> clean AuditService & StripePayment
    let down = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &report.repo.custom_ignores,
        "/charge",
        TraceDirection::Down,
        4,
    )
    .expect("trace down across clean/dirty");
    assert!(down.iter().any(|h| {
        h.hop == 1
            && h.edge_type == "XML_MAPS_TO"
            && h.target_fqn == "com.acme.web.ChargeServlet.handleChargeRequest"
            && h.is_dirty
    }));
    assert!(down.iter().any(|h| {
        h.hop == 2
            && h.edge_type == "CALLS"
            && h.source_fqn == "com.acme.web.ChargeServlet.handleChargeRequest"
            && h.target_fqn == "com.acme.audit.AuditService.recordAudit"
            && h.is_dirty
    }));
    assert!(down.iter().any(|h| {
        h.hop == 3
            && h.edge_type == "IMPLEMENTS"
            && h.target_fqn == "com.acme.payment.StripePayment.charge"
    }));
    assert!(!down.iter().any(|h| h.target_fqn.ends_with("doPost")));

    // 4. Baseline SQLite DB was never mutated by overlay queries
    let sha_after = store::get_meta(&conn, "last_indexed_sha")
        .expect("read meta after")
        .expect("sha present");
    assert_eq!(sha_after, baseline_sha);
    let stale_db_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM symbols WHERE short_name = 'doPost'",
            [],
            |r| r.get(0),
        )
        .expect("query baseline db");
    assert_eq!(stale_db_count, 1);
}

#[test]
fn untracked_new_file_links_to_committed_service_in_trace() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    let root = repo_dir.path();

    fs::create_dir_all(root.join("src/com/acme/audit")).expect("audit dir");
    fs::write(
        root.join("src/com/acme/audit/AuditService.java"),
        "package com.acme.audit;\n\npublic class AuditService {\n    public void recordAudit(String id) {\n        System.out.println(id);\n    }\n}\n",
    )
    .expect("write AuditService.java");

    init_git_repo_and_commit(root, "initial");

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let report = index_repository(&store_handle, root, &[], false).expect("index");

    // Create an untracked file calling the committed service
    fs::create_dir_all(root.join("src/com/acme/web")).expect("web dir");
    fs::write(
        root.join("src/com/acme/web/WebhookRunner.java"),
        r#"package com.acme.web;

import com.acme.audit.AuditService;

public class WebhookRunner {
    public void dispatch(AuditService svc, String eventId) {
        svc.recordAudit(eventId);
    }
}
"#,
    )
    .expect("write untracked WebhookRunner.java");

    let hits = search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "WebhookRunner",
        None,
        10,
    )
    .expect("search untracked");
    assert!(hits
        .iter()
        .any(|h| h.fqn == "com.acme.web.WebhookRunner" && h.is_dirty));

    let down = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "com.acme.web.WebhookRunner.dispatch",
        TraceDirection::Down,
        2,
    )
    .expect("trace down from untracked");
    assert!(down.iter().any(|h| {
        h.hop == 1
            && h.edge_type == "CALLS"
            && h.target_fqn == "com.acme.audit.AuditService.recordAudit"
            && h.is_dirty
    }));

    let up = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "com.acme.audit.AuditService.recordAudit",
        TraceDirection::Up,
        2,
    )
    .expect("trace up to untracked");
    assert!(up.iter().any(|h| {
        h.hop == 1
            && h.edge_type == "CALLS"
            && h.target_fqn == "com.acme.web.WebhookRunner.dispatch"
            && h.is_dirty
    }));
}

#[test]
fn uncommitted_deletion_and_rename_hide_stale_symbols() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    let root = repo_dir.path();

    fs::create_dir_all(root.join("src/demo")).expect("demo dir");
    fs::write(
        root.join("src/demo/ServiceA.java"),
        "package demo;\npublic class ServiceA {\n    public void callAll(ServiceB b, ServiceC c) {\n        b.workB();\n        c.workC();\n    }\n}\n",
    )
    .expect("ServiceA");
    fs::write(
        root.join("src/demo/ServiceB.java"),
        "package demo;\npublic class ServiceB { public void workB() {} }\n",
    )
    .expect("ServiceB");
    fs::write(
        root.join("src/demo/ServiceC.java"),
        "package demo;\npublic class ServiceC { public void workC() {} }\n",
    )
    .expect("ServiceC");

    init_git_repo_and_commit(root, "initial");

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let report = index_repository(&store_handle, root, &[], false).expect("index");

    // Uncommitted deletion of ServiceC.java and uncommitted git mv rename of ServiceB.java
    fs::remove_file(root.join("src/demo/ServiceC.java")).expect("delete ServiceC");
    run_git_cmd(
        root,
        &["mv", "src/demo/ServiceB.java", "src/demo/RenamedBeta.java"],
    );
    fs::write(
        root.join("src/demo/RenamedBeta.java"),
        "package demo;\npublic class RenamedBeta { public void renamedWork() {} }\n",
    )
    .expect("rewrite RenamedBeta");

    assert!(search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "workC",
        None,
        10,
    )
    .expect("search deleted workC")
    .is_empty());

    assert!(search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "workB",
        None,
        10,
    )
    .expect("search renamed-away workB")
    .is_empty());

    let renamed_hits = search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "renamedWork",
        None,
        10,
    )
    .expect("search renamedWork");
    assert_eq!(renamed_hits.len(), 1);
    assert!(renamed_hits[0].is_dirty);

    let down = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "demo.ServiceA.callAll",
        TraceDirection::Down,
        2,
    )
    .expect("trace down after deletion");
    assert!(!down.iter().any(|h| h.target_fqn == "demo.ServiceC.workC"));
    assert!(!down.iter().any(|h| h.target_fqn == "demo.ServiceB.workB"));
}

#[test]
fn non_git_directory_fallback_queries_succeed_with_is_dirty_false() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("non-git repo dir");
    let root = repo_dir.path();

    build_sample_payment_project(root, false);
    assert!(!root.join(".git").exists());

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let report = index_repository(&store_handle, root, &[], false).expect("index non-git");
    assert_eq!(report.mode, "hash_diff");

    let hits = search_symbols(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "StripePayment",
        None,
        10,
    )
    .expect("search non-git");
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| !h.is_dirty));

    let slices = read_symbol(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "com.acme.web.ChargeServlet.doPost",
        true,
    )
    .expect("read non-git symbol");
    assert_eq!(slices.len(), 1);
    assert!(!slices[0].is_dirty);

    let trace = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "/charge",
        TraceDirection::Down,
        3,
    )
    .expect("trace non-git");
    assert!(!trace.is_empty());
    assert!(trace.iter().all(|h| !h.is_dirty));
}

fn parse_content_length_responses(raw: &[u8]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let rest = std::str::from_utf8(&raw[pos..]).expect("valid utf8");
        let hdr_end = rest.find("\r\n\r\n").expect("header terminator");
        let header_block = &rest[..hdr_end];
        let len: usize = header_block
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse().ok()
                } else {
                    None
                }
            })
            .expect("Content-Length header");
        let body_start = pos + hdr_end + 4;
        let body_end = body_start + len;
        let val: serde_json::Value =
            serde_json::from_slice(&raw[body_start..body_end]).expect("valid json payload");
        out.push(val);
        pos = body_end;
    }
    out
}

fn frame_content_length(msg: &serde_json::Value) -> Vec<u8> {
    let json = serde_json::to_string(msg).expect("serialize");
    format!("Content-Length: {}\r\n\r\n{}", json.len(), json).into_bytes()
}

#[test]
fn mcp_lifecycle_and_dual_framing_newline_and_content_length() {
    let cache_dir = TempDir::new().expect("cache dir");
    let store_handle = CacheStore::with_base_dir(cache_dir.path());

    let msgs = vec![
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "test" } }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "ping"
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list"
        }),
    ];

    // 1. Newline-delimited JSON mode (with leading empty line)
    let mut nl_input = Vec::from(b"\n".as_slice());
    for m in &msgs {
        nl_input.extend_from_slice(serde_json::to_string(m).expect("json").as_bytes());
        nl_input.push(b'\n');
    }

    let mut nl_output = Vec::new();
    serve_mcp(
        &store_handle,
        std::io::Cursor::new(nl_input),
        &mut nl_output,
    )
    .expect("serve_mcp newline");

    let nl_text = String::from_utf8(nl_output).expect("utf8 output");
    let nl_lines: Vec<&str> = nl_text.lines().collect();
    // Notification must emit 0 responses, so 4 incoming -> 3 responses
    assert_eq!(nl_lines.len(), 3);

    let r1: serde_json::Value = serde_json::from_str(nl_lines[0]).expect("resp 1");
    assert_eq!(r1["id"], 1);
    assert_eq!(r1["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(r1["result"]["capabilities"]["tools"], serde_json::json!({}));
    assert_eq!(r1["result"]["serverInfo"]["name"], "faggio");
    assert_eq!(
        r1["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    let r2: serde_json::Value = serde_json::from_str(nl_lines[1]).expect("resp 2");
    assert_eq!(r2["id"], 2);
    assert_eq!(r2["result"], serde_json::json!({}));

    let r3: serde_json::Value = serde_json::from_str(nl_lines[2]).expect("resp 3");
    assert_eq!(r3["id"], 3);
    let tools = r3["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "faggio_skeleton",
            "faggio_search",
            "faggio_symbol",
            "faggio_trace",
            "faggio_index"
        ]
    );

    // 2. Content-Length framed mode
    let mut cl_input = Vec::new();
    for m in &msgs {
        cl_input.extend_from_slice(&frame_content_length(m));
    }

    let mut cl_output = Vec::new();
    serve_mcp(
        &store_handle,
        std::io::Cursor::new(cl_input),
        &mut cl_output,
    )
    .expect("serve_mcp content-length");

    let cl_resps = parse_content_length_responses(&cl_output);
    assert_eq!(cl_resps.len(), 3);
    assert_eq!(cl_resps[0]["result"]["serverInfo"]["name"], "faggio");
    assert_eq!(cl_resps[1]["result"], serde_json::json!({}));
    assert_eq!(cl_resps[2]["result"]["tools"].as_array().unwrap().len(), 5);
}

#[test]
fn mcp_cold_start_auto_indexes_and_serves_tools_with_dirty_overlay() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    let root = repo_dir.path();
    let root_str = root.to_string_lossy().into_owned();

    build_sample_payment_project(root, false);
    init_git_repo_and_commit(root, "initial");

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    assert!(store_handle.list_repos().expect("list").is_empty());

    // First session: unindexed repo -> cold-start auto-index triggered on faggio_search
    let reqs = [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "faggio_search",
                "arguments": { "query": "StripePayment", "kind": "class", "path": root_str }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "faggio_skeleton",
                "arguments": { "path": root.join("src/com/acme/payment/StripePayment.java").to_string_lossy() }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "faggio_symbol",
                "arguments": { "fqn": "com.acme.web.ChargeServlet.doPost", "callees": true, "path": root_str }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "faggio_trace",
                "arguments": { "fqn": "/charge", "direction": "down", "hops": 4, "path": root_str }
            }
        }),
    ];

    let mut input = Vec::new();
    for r in &reqs {
        input.extend_from_slice(serde_json::to_string(r).unwrap().as_bytes());
        input.push(b'\n');
    }

    let mut output = Vec::new();
    serve_mcp(&store_handle, std::io::Cursor::new(input), &mut output).expect("serve_mcp");

    assert_eq!(store_handle.list_repos().expect("list after").len(), 1);

    let out_str = String::from_utf8(output).expect("utf8");
    let resps: Vec<serde_json::Value> = out_str
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    assert_eq!(resps.len(), 4);

    assert_eq!(resps[0]["result"]["isError"], false);
    assert!(resps[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("com.acme.payment.StripePayment"));

    assert_eq!(resps[1]["result"]["isError"], false);
    assert!(resps[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("public boolean charge(String accountId, int cents) { ... }"));

    assert_eq!(resps[2]["result"]["isError"], false);
    let sym_text = resps[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(sym_text.contains("gateway.charge(accountId, cents);"));
    assert!(sym_text.contains("boolean charge(String accountId, int cents)"));

    assert_eq!(resps[3]["result"]["isError"], false);
    let trace_text = resps[3]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(trace_text.contains("com.acme.web.ChargeServlet.doPost"));
    assert!(trace_text.contains("com.acme.payment.StripePayment.charge"));

    // Modify ChargeServlet.java in working tree without committing -> MCP reflects [dirty]
    fs::write(
        root.join("src/com/acme/web/ChargeServlet.java"),
        r#"package com.acme.web;

import com.acme.payment.PaymentInterface;

public class ChargeServlet {
    private PaymentInterface gateway;

    public void processPayment(String accountId, int cents) {
        gateway.charge(accountId, cents);
    }
}
"#,
    )
    .expect("dirty edit");

    let dirty_reqs = [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "faggio_search",
                "arguments": { "query": "processPayment", "path": root_str }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "faggio_trace",
                "arguments": { "fqn": "/charge", "direction": "down", "hops": 3, "path": root_str }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "faggio_index",
                "arguments": { "path": root_str }
            }
        }),
    ];

    let mut dirty_in = Vec::new();
    for r in &dirty_reqs {
        dirty_in.extend_from_slice(serde_json::to_string(r).unwrap().as_bytes());
        dirty_in.push(b'\n');
    }
    let mut dirty_out = Vec::new();
    serve_mcp(&store_handle, std::io::Cursor::new(dirty_in), &mut dirty_out)
        .expect("serve_mcp dirty");

    let dirty_resps: Vec<serde_json::Value> = String::from_utf8(dirty_out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(dirty_resps.len(), 3);

    let search_dirty = dirty_resps[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(search_dirty.contains("[dirty]"));
    assert!(search_dirty.contains("com.acme.web.ChargeServlet.processPayment"));

    let trace_dirty = dirty_resps[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(trace_dirty.contains("[dirty]"));
    assert!(trace_dirty.contains("com.acme.web.ChargeServlet.processPayment"));

    let index_txt = dirty_resps[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(index_txt.contains("Indexed"));
}

#[test]
fn mcp_error_handling_unknown_tool_and_missing_symbol() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    let root = repo_dir.path();
    let root_str = root.to_string_lossy().into_owned();

    build_sample_payment_project(root, false);
    let store_handle = CacheStore::with_base_dir(cache_dir.path());

    let reqs = [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "faggio_nonexistent_tool",
                "arguments": {}
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "faggio_symbol",
                "arguments": { "fqn": "com.acme.DoesNotExist", "path": root_str }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "ping"
        }),
    ];

    let mut input = Vec::new();
    for r in &reqs {
        input.extend_from_slice(serde_json::to_string(r).unwrap().as_bytes());
        input.push(b'\n');
    }

    let mut output = Vec::new();
    serve_mcp(&store_handle, std::io::Cursor::new(input), &mut output)
        .expect("serve_mcp error resilience");

    let resps: Vec<serde_json::Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(resps.len(), 3);

    // Unknown tool -> JSON-RPC -32601 error
    assert_eq!(resps[0]["id"], 1);
    assert_eq!(resps[0]["error"]["code"], -32601);

    // Missing symbol -> tool result with isError: true
    assert_eq!(resps[1]["id"], 2);
    assert_eq!(resps[1]["result"]["isError"], true);
    assert!(resps[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("not found"));

    // Subsequent ping still succeeds cleanly
    assert_eq!(resps[2]["id"], 3);
    assert_eq!(resps[2]["result"], serde_json::json!({}));
}

#[test]
fn ui_server_enforces_localhost_host_and_session_token() {
    let cache_dir = TempDir::new().expect("cache dir");
    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let token = generate_session_token();
    assert_eq!(token.len(), 16);

    // 1. GET / serves SPA HTML with injected session token
    let home_req = HttpRequest::new("GET", "/");
    let home_resp = handle_http_request(&store_handle, &token, &home_req);
    assert_eq!(home_resp.status, 200);
    let html = home_resp.body_text().expect("utf8 html");
    assert!(html.contains(&format!("window.__FAGGIO_TOKEN__ = \"{token}\";")));
    assert!(!html.contains("__FAGGIO_SESSION_TOKEN__"));

    // 2. /api/* without X-Faggio-Token returns 401
    let no_tok_req = HttpRequest::new("GET", "/api/repos");
    let no_tok_resp = handle_http_request(&store_handle, &token, &no_tok_req);
    assert_eq!(no_tok_resp.status, 401);

    // 3. /api/* with invalid X-Faggio-Token returns 401
    let bad_tok_req = HttpRequest::new("GET", "/api/stats").with_header("X-Faggio-Token", "wrong");
    let bad_tok_resp = handle_http_request(&store_handle, &token, &bad_tok_req);
    assert_eq!(bad_tok_resp.status, 401);

    // 4. Non-localhost Host header rejected with 403 Forbidden (even with valid token)
    let evil_host_req = HttpRequest::new("GET", "/api/repos")
        .with_header("Host", "evil.example.com:7842")
        .with_header("X-Faggio-Token", &token);
    let evil_host_resp = handle_http_request(&store_handle, &token, &evil_host_req);
    assert_eq!(evil_host_resp.status, 403);

    let evil_home_req = HttpRequest::new("GET", "/").with_header("Host", "192.168.1.10:7842");
    assert_eq!(
        handle_http_request(&store_handle, &token, &evil_home_req).status,
        403
    );

    // Missing Host header rejected with 403
    let missing_host = HttpRequest::new("GET", "/api/repos")
        .without_header("Host")
        .with_header("X-Faggio-Token", &token);
    assert_eq!(
        handle_http_request(&store_handle, &token, &missing_host).status,
        403
    );

    // 5. Valid localhost variants + valid token return 200
    for valid_host in ["localhost:7842", "127.0.0.1:7842", "[::1]:7842"] {
        let ok_req = HttpRequest::new("GET", "/api/repos")
            .with_header("Host", valid_host)
            .with_header("X-Faggio-Token", &token);
        let ok_resp = handle_http_request(&store_handle, &token, &ok_req);
        assert_eq!(ok_resp.status, 200);
        let parsed: serde_json::Value =
            serde_json::from_slice(&ok_resp.body).expect("json repos");
        assert_eq!(parsed["repos"], serde_json::json!([]));
    }
}

#[test]
fn event_log_telemetry_and_ui_api_routes_including_dirty_swimlanes() {
    let cache_dir = TempDir::new().expect("cache dir");
    let repo_dir = TempDir::new().expect("repo dir");
    let root = repo_dir.path();

    run_git_cmd(root, &["init"]);
    run_git_cmd(root, &["config", "user.email", "test@example.com"]);
    run_git_cmd(root, &["config", "user.name", "Test User"]);
    build_sample_payment_project(root, false);
    run_git_cmd(root, &["add", "."]);
    run_git_cmd(root, &["commit", "-m", "initial commit"]);

    let store_handle = CacheStore::with_base_dir(cache_dir.path());
    let report = index_repository(&store_handle, root, &[], false).expect("index_repository");
    let repo_hash_str = report.repo.repo_hash.clone();

    // Run skeletonize with telemetry, symbol read, trace, and MCP calls (one valid, one missing -> warn)
    let registry = LanguageRegistry::default();
    let skel_report =
        generate_skeletons_with_telemetry(&store_handle, &root.join("src"), &registry)
            .expect("skeleton telemetry");
    assert!(skel_report.total_raw_bytes > skel_report.total_skeleton_bytes);

    let _ = read_symbol(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "com.acme.web.ChargeServlet.doPost",
        true,
    )
    .expect("read_symbol");

    let _ = trace_impact(
        &report.repo.root_path,
        &report.repo.db_path,
        &[],
        "/charge",
        TraceDirection::Down,
        3,
    )
    .expect("trace_impact");

    let root_str = root.to_string_lossy().into_owned();
    let mcp_reqs = [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "faggio_search",
                "arguments": { "query": "StripePayment", "path": root_str }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "faggio_symbol",
                "arguments": { "fqn": "com.acme.MissingTarget", "path": root_str }
            }
        }),
    ];
    let mut mcp_in = Vec::new();
    for r in &mcp_reqs {
        mcp_in.extend_from_slice(serde_json::to_string(r).unwrap().as_bytes());
        mcp_in.push(b'\n');
    }
    let mut mcp_out = Vec::new();
    serve_mcp(&store_handle, std::io::Cursor::new(mcp_in), &mut mcp_out)
        .expect("serve_mcp telemetry");

    // Verify direct query_events filters and load_telemetry_summary
    let all_events = query_events(&report.repo.db_path, None, None, 50).expect("all events");
    assert!(all_events.len() >= 6);
    assert!(all_events.iter().any(|e| e.source == "indexer" && e.event_type == "index"));
    assert!(all_events.iter().any(|e| e.source == "cli" && e.event_type == "skeleton"));
    assert!(all_events.iter().any(|e| e.source == "mcp" && e.event_type == "search"));

    let warn_events = query_events(&report.repo.db_path, None, Some("warn"), 50).expect("warn");
    assert!(warn_events.iter().all(|e| e.level == "warn"));
    assert!(!warn_events.is_empty());

    let telemetry = load_telemetry_summary(&report.repo.db_path).expect("telemetry summary");
    assert!(telemetry.total_raw_tokens > telemetry.total_served_tokens);
    assert!(telemetry.overall_reduction_pct > 0.0);
    assert!(telemetry.by_tool.iter().any(|t| t.event_type == "skeleton"));

    let token = generate_session_token();

    // Verify GET /api/logs?repo=...&source=mcp
    let logs_req = HttpRequest::new(
        "GET",
        &format!("/api/logs?repo={repo_hash_str}&source=mcp&limit=20"),
    )
    .with_header("X-Faggio-Token", &token);
    let logs_resp = handle_http_request(&store_handle, &token, &logs_req);
    assert_eq!(logs_resp.status, 200);
    let logs_json: serde_json::Value = serde_json::from_slice(&logs_resp.body).expect("logs json");
    let logs_arr = logs_json["events"].as_array().expect("events array");
    assert!(logs_arr.len() >= 2);
    assert!(logs_arr.iter().all(|ev| ev["source"] == "mcp"));

    // Verify GET /api/stats
    let stats_req = HttpRequest::new("GET", &format!("/api/stats?repo={repo_hash_str}"))
        .with_header("X-Faggio-Token", &token);
    let stats_resp = handle_http_request(&store_handle, &token, &stats_req);
    assert_eq!(stats_resp.status, 200);
    let stats_json: serde_json::Value =
        serde_json::from_slice(&stats_resp.body).expect("stats json");
    assert_eq!(stats_json["repo_hash"], repo_hash_str);
    assert!(stats_json["symbol_count"].as_u64().unwrap() > 0);
    assert_eq!(stats_json["dirty_files"], 0);
    assert!(
        stats_json["telemetry"]["overall_reduction_pct"]
            .as_f64()
            .unwrap()
            > 0.0
    );

    // Modify ChargeServlet.java in the working tree without committing -> dirty overlay lane 3
    fs::write(
        root.join("src/com/acme/web/ChargeServlet.java"),
        r#"package com.acme.web;

import com.acme.payment.PaymentInterface;

public class ChargeServlet {
    private PaymentInterface gateway;

    public void processPayment(String accountId, int cents) {
        gateway.charge(accountId, cents);
    }
}
"#,
    )
    .expect("dirty edit");

    // Verify GET /api/trace produces swimlane nodes/edges across clean XML (lane 0) & dirty node (lane 3)
    let trace_req = HttpRequest::new(
        "GET",
        &format!("/api/trace?repo={repo_hash_str}&fqn=%2Fcharge&direction=down&hops=3"),
    )
    .with_header("X-Faggio-Token", &token);
    let trace_resp = handle_http_request(&store_handle, &token, &trace_req);
    assert_eq!(trace_resp.status, 200);
    let trace_json: serde_json::Value =
        serde_json::from_slice(&trace_resp.body).expect("trace json");
    let nodes = trace_json["nodes"].as_array().expect("nodes array");
    let edges = trace_json["edges"].as_array().expect("edges array");
    assert!(!edges.is_empty());

    assert!(nodes.iter().any(|n| {
        n["fqn"] == "web.xml:ChargeServlet:/charge" && n["lane"] == 0 && n["is_dirty"] == false
    }));
    assert!(nodes.iter().any(|n| {
        n["fqn"] == "com.acme.web.ChargeServlet.processPayment"
            && n["lane"] == 3
            && n["is_dirty"] == true
    }));

    // Verify GET /api/symbol with skeleton=true & callees=true
    let sym_req = HttpRequest::new(
        "GET",
        &format!(
            "/api/symbol?repo={repo_hash_str}&fqn=com.acme.web.ChargeServlet.processPayment&callees=true&skeleton=true"
        ),
    )
    .with_header("X-Faggio-Token", &token);
    let sym_resp = handle_http_request(&store_handle, &token, &sym_req);
    assert_eq!(sym_resp.status, 200);
    let sym_json: serde_json::Value = serde_json::from_slice(&sym_resp.body).expect("symbol json");
    assert_eq!(sym_json["slices"][0]["is_dirty"], true);
    assert!(sym_json["slices"][0]["source_text"]
        .as_str()
        .unwrap()
        .contains("gateway.charge"));
    assert!(sym_json["skeleton"]["skeleton_text"]
        .as_str()
        .unwrap()
        .contains("public void processPayment(String accountId, int cents) { ... }"));

    // Verify POST /api/index re-indexes after commit and clears dirty overlay count
    run_git_cmd(root, &["add", "."]);
    run_git_cmd(root, &["commit", "-m", "commit servlet edit"]);
    let idx_req = HttpRequest::new("POST", &format!("/api/index?repo={repo_hash_str}"))
        .with_header("X-Faggio-Token", &token);
    let idx_resp = handle_http_request(&store_handle, &token, &idx_req);
    assert_eq!(idx_resp.status, 200);
    let idx_json: serde_json::Value = serde_json::from_slice(&idx_resp.body).expect("index json");
    assert_eq!(idx_json["report"]["mode"], "git_diff");

    let stats_after = handle_http_request(&store_handle, &token, &stats_req);
    let stats_after_json: serde_json::Value =
        serde_json::from_slice(&stats_after.body).expect("stats after");
    assert_eq!(stats_after_json["dirty_files"], 0);
}
