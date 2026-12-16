/// Classifies a Java method invocation by its resolved receiver type and method name
/// against Models-as-Data (MaD) external I/O boundary rules.
///
/// Returns one of `"DB_IO"`, `"HTTP_OUT"`, `"FILE_IO"`, or `"XML_IO"` when matched.
pub fn classify_sink(receiver_type: &str, method_name: &str) -> Option<&'static str> {
    let base = receiver_type
        .split('<')
        .next()
        .unwrap_or(receiver_type)
        .trim();
    if base.is_empty() || method_name.is_empty() {
        return None;
    }
    let simple = base.rsplit('.').next().unwrap_or(base).trim();
    if simple.is_empty() {
        return None;
    }

    if is_db_io_sink(simple, method_name) {
        return Some("DB_IO");
    }
    if is_http_out_sink(simple, method_name) {
        return Some("HTTP_OUT");
    }
    if is_file_io_sink(simple, method_name) {
        return Some("FILE_IO");
    }
    if is_xml_io_sink(simple, method_name) {
        return Some("XML_IO");
    }

    None
}

fn is_db_io_sink(simple_type: &str, method_name: &str) -> bool {
    let matches_method = matches!(
        method_name,
        "executeQuery" | "executeUpdate" | "prepareStatement" | "persist" | "merge" | "save"
    );
    if !matches_method {
        return false;
    }
    simple_type.ends_with("Connection")
        || simple_type.ends_with("Statement")
        || simple_type.ends_with("EntityManager")
        || simple_type.ends_with("Repository")
        || simple_type.ends_with("Dao")
        || simple_type.ends_with("DAO")
}

fn is_http_out_sink(simple_type: &str, method_name: &str) -> bool {
    let matches_method = matches!(
        method_name,
        "execute"
            | "send"
            | "postForEntity"
            | "exchange"
            | "openConnection"
            | "getWriter"
            | "getOutputStream"
    );
    if !matches_method {
        return false;
    }
    simple_type.ends_with("HttpClient")
        || simple_type.ends_with("RestTemplate")
        || simple_type.ends_with("WebClient")
        || simple_type == "URL"
        || simple_type == "HttpServletResponse"
        || simple_type.ends_with("HttpServletResponse")
}

fn is_file_io_sink(simple_type: &str, method_name: &str) -> bool {
    let matches_method = matches!(
        method_name,
        "write" | "writeString" | "newOutputStream" | "newBufferedWriter" | "delete"
    );
    if !matches_method {
        return false;
    }
    simple_type == "Files"
        || simple_type.ends_with("FileOutputStream")
        || simple_type.ends_with("FileWriter")
}

fn is_xml_io_sink(simple_type: &str, method_name: &str) -> bool {
    let matches_method = matches!(method_name, "marshal" | "transform" | "writeValueAsString");
    if !matches_method {
        return false;
    }
    simple_type.ends_with("Marshaller")
        || simple_type.ends_with("Transformer")
        || simple_type.ends_with("ObjectMapper")
}

#[cfg(test)]
mod tests {
    use super::classify_sink;

    #[test]
    fn classifies_db_http_file_and_xml_sinks() {
        assert_eq!(
            classify_sink("java.sql.PreparedStatement", "executeUpdate"),
            Some("DB_IO")
        );
        assert_eq!(
            classify_sink("java.sql.Connection", "prepareStatement"),
            Some("DB_IO")
        );
        assert_eq!(
            classify_sink("jakarta.persistence.EntityManager", "persist"),
            Some("DB_IO")
        );
        assert_eq!(
            classify_sink("com.acme.UserRepository", "save"),
            Some("DB_IO")
        );
        assert_eq!(
            classify_sink("com.acme.OrderDao", "merge"),
            Some("DB_IO")
        );

        assert_eq!(
            classify_sink("java.net.http.HttpClient", "send"),
            Some("HTTP_OUT")
        );
        assert_eq!(
            classify_sink("org.springframework.web.client.RestTemplate", "postForEntity"),
            Some("HTTP_OUT")
        );
        assert_eq!(classify_sink("java.net.URL", "openConnection"), Some("HTTP_OUT"));
        assert_eq!(
            classify_sink("javax.servlet.http.HttpServletResponse", "getWriter"),
            Some("HTTP_OUT")
        );

        assert_eq!(
            classify_sink("java.nio.file.Files", "writeString"),
            Some("FILE_IO")
        );
        assert_eq!(
            classify_sink("java.io.FileOutputStream", "write"),
            Some("FILE_IO")
        );
        assert_eq!(
            classify_sink("java.io.BufferedFileWriter", "write"),
            Some("FILE_IO")
        );

        assert_eq!(
            classify_sink("jakarta.xml.bind.Marshaller", "marshal"),
            Some("XML_IO")
        );
        assert_eq!(
            classify_sink("javax.xml.transform.Transformer", "transform"),
            Some("XML_IO")
        );
        assert_eq!(
            classify_sink("com.fasterxml.jackson.databind.ObjectMapper", "writeValueAsString"),
            Some("XML_IO")
        );

        assert_eq!(classify_sink("java.util.List", "add"), None);
        assert_eq!(classify_sink("", "save"), None);
        assert_eq!(classify_sink("com.acme.UserRepository", "findById"), None);
    }
}
