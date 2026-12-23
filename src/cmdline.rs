//! Linux cloud-init's datasource choice on the kernel command line:
//! `ds=nocloud;s=<url>;i=<instance-id>;h=<hostname>`, or `ds=nocloud-net;…`.

#[derive(Debug, Default, Clone, PartialEq)]
pub struct CmdlineDs {
    /// `s=` or `seedfrom=`: an `http://` base URL, or a local directory.
    pub seed_from: Option<String>,
    /// `i=` or `instance-id=`
    pub instance_id: Option<String>,
    /// `h=` or `local-hostname=`
    pub local_hostname: Option<String>,
}

/// The NoCloud choice of the running kernel's command line, if it makes one.
pub fn read() -> Option<CmdlineDs> {
    parse(&std::fs::read_to_string("/proc/cmdline").ok()?)
}

pub fn parse(cmdline: &str) -> Option<CmdlineDs> {
    cmdline.split_whitespace().find_map(|token| {
        // A boot loader may quote the parameter for its ';'.
        let token = token.replace('"', "");
        let mut parts = token.strip_prefix("ds=")?.split(';');
        let name = parts.next()?;
        if !["nocloud", "nocloud-net"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
        {
            return None;
        }
        let mut ds = CmdlineDs::default();
        for (key, value) in parts.filter_map(|p| p.split_once('=')) {
            let slot = match key {
                "s" | "seedfrom" => &mut ds.seed_from,
                "i" | "instance-id" => &mut ds.instance_id,
                "h" | "local-hostname" => &mut ds.local_hostname,
                _ => continue,
            };
            *slot = (!value.is_empty()).then(|| value.to_string());
        }
        Some(ds)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_nocloud_choice() {
        assert_eq!(parse("root=/dev/sda1 ro quiet"), None);
        assert_eq!(parse("ds=ec2 xds=nocloud ds=nocloudy;s=x"), None);
    }

    #[test]
    fn seed_url_and_overrides() {
        let ds = parse("ro ds=nocloud;s=http://10.0.0.1:8080/seed/?a=b;h=node1;i=iid-7 quiet\n")
            .unwrap();
        assert_eq!(
            ds.seed_from.as_deref(),
            Some("http://10.0.0.1:8080/seed/?a=b")
        );
        assert_eq!(ds.local_hostname.as_deref(), Some("node1"));
        assert_eq!(ds.instance_id.as_deref(), Some("iid-7"));
    }

    #[test]
    fn other_spellings() {
        assert_eq!(parse("ds=nocloud"), Some(CmdlineDs::default()));
        assert_eq!(parse("ds=nocloud;s="), Some(CmdlineDs::default()));
        for line in [
            "ds=nocloud-net;s=http://h/",
            "ds=nocloud-net;seedfrom=http://h/",
            "\"ds=nocloud;s=http://h/\"",
            "ds=\"nocloud;s=http://h/\"",
            "ds=NoCloud;;x;s=http://h/",
        ] {
            let ds = parse(line).unwrap();
            assert_eq!(ds.seed_from.as_deref(), Some("http://h/"), "{line}");
        }
    }
}
