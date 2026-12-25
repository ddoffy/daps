use crate::encryption::{DecryptError, Encryption, looks_encrypted};
use crate::utils::{open_private, prepare_store_dir, replace_first_line_containing};
use rusoto_core::{Region, RusotoError};
use rusoto_secretsmanager::{
    CreateSecretRequest, GetSecretValueRequest, ListSecretsRequest, PutSecretValueRequest,
    SecretsManager, SecretsManagerClient,
};
use rusoto_ssm::{GetParameterRequest, GetParametersByPathRequest, Ssm, SsmClient};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};

pub struct ParameterCompleter {
    pub parameters: HashMap<String, Vec<String>>,
    pub values: HashMap<String, String>,
    pub secrets: HashMap<String, String>,
    pub client: SsmClient,
    pub secrets_client: SecretsManagerClient,
    pub base_path: String,
    pub refresh: bool,
    pub store_dir: String,
    pub verbose: bool,
    pub metadata: HashMap<String, String>,
    pub encryption: Encryption,
    pub search_result: Vec<String>,
}

impl ParameterCompleter {
    /// Creates a platform-appropriate file path for parameter storage.
    pub fn get_file_path(&self, base_path: &str, file_type: &str) -> String {
        if cfg!(target_os = "windows") {
            format!("{}\\{}_{}.txt", self.store_dir, file_type, base_path)
        } else {
            format!("{}/{}_{}.txt", self.store_dir, file_type, base_path)
        }
    }

    /// Returns a sanitized version of `base_path` (slashes replaced with underscores).
    pub fn get_sanitized_base_path(&self) -> String {
        self.base_path.replace('/', "_")
    }

    pub fn new(
        region: Region,
        base_path: String,
        refresh: bool,
        store_dir: String,
        verbose: bool,
        encryption: Encryption,
    ) -> Self {
        let secrets_client = SecretsManagerClient::new(region.clone());
        let client = SsmClient::new(region);

        if let Err(e) = prepare_store_dir(&store_dir) {
            eprintln!("Warning: cannot secure cache directory {}: {}", store_dir, e);
        }

        Self {
            parameters: HashMap::new(),
            client,
            secrets_client,
            base_path,
            values: HashMap::new(),
            secrets: HashMap::new(),
            refresh,
            store_dir,
            verbose,
            metadata: HashMap::new(),
            encryption,
            search_result: Vec::new(),
        }
    }

    pub async fn set_parameter(
        &self,
        path: &str,
        value: String,
        param_type: Option<String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let request = rusoto_ssm::PutParameterRequest {
            name: path.to_string(),
            value,
            overwrite: Some(true),
            type_: param_type,
            tier: None,
            data_type: None,
            allowed_pattern: None,
            description: None,
            key_id: None,
            policies: None,
            tags: None,
        };

        self.client.put_parameter(request).await?;
        Ok(())
    }

    pub async fn update_all(
        &mut self,
        path: &str,
        value: String,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.log(format!("Updating parameter: {}", path).as_str());

        let base_path = self.get_sanitized_base_path();
        let values_file = self.get_file_path(&base_path, "values");

        // Encrypt before moving value into the map
        let encrypted_value = self.encryption.encrypt_value(&value);
        let new_line = format!("{}: {}\n", path, encrypted_value);

        Self::process_parameter_path(path, &mut self.parameters);
        // Move value — no clone needed
        self.values.insert(path.to_string(), value);

        self.log(format!("Writing value to file: {}", values_file).as_str());

        open_private(&values_file, true)?
            .write_all(new_line.as_bytes())?;

        // Pass by reference — no HashMap clone
        self.write_parameters_to_file(&base_path, &self.parameters)?;

        self.log("Updated all parameters and values");
        Ok(())
    }

    pub async fn change_value(
        &mut self,
        path: &str,
        value: String,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let request = GetParameterRequest {
            name: path.to_string(),
            with_decryption: Some(true),
            ..Default::default()
        };

        self.log(format!("Fetching parameter: {}", path).as_str());

        let result = self.client.get_parameter(request).await?;

        if let Some(param) = result.parameter {
            self.set_parameter(path, value.clone(), param.type_).await?;
        }

        self.log(format!("Setting parameter: {}", path).as_str());

        self.values.insert(path.to_string(), value.clone());

        let base_path = self.get_sanitized_base_path();
        let file_path = self.get_file_path(&base_path, "values");

        let encrypted_value = self.encryption.encrypt_value(&value);
        replace_first_line_containing(
            &file_path,
            path,
            format!("{}: {}", path, encrypted_value).as_str(),
        )?;

        self.log(format!("Updated parameter: {}", path).as_str());
        Ok(value)
    }

    pub async fn get_set_values(
        &mut self,
        paths: &str,
    ) -> Result<HashMap<String, String>, Box<dyn std::error::Error>> {
        let mut request = GetParametersByPathRequest {
            path: paths.to_string(),
            recursive: Some(true),
            with_decryption: Some(true),
            ..Default::default()
        };

        self.log(format!("Fetching parameters from path: {}", paths).as_str());

        // Collect all pages first so we hold no borrow across the &mut self calls below
        let mut raw: Vec<(String, String)> = Vec::new();
        loop {
            let result = self.client.get_parameters_by_path(request.clone()).await?;
            let next_token = result.next_token;

            if let Some(params) = result.parameters {
                for param in params {
                    if let (Some(name), Some(value)) = (param.name, param.value) {
                        raw.push((name, value));
                    }
                }
            }

            match next_token {
                Some(token) => request.next_token = Some(token),
                None => break,
            }
        }

        // Process: update local cache then build the results map.
        // Value is cloned once for update_all; name is moved into results.
        let mut results = HashMap::with_capacity(raw.len());
        for (name, value) in raw {
            self.update_all(&name, value.clone()).await?;
            results.insert(name, value);
        }

        self.log(format!("Fetched {} parameters", results.len()).as_str());
        if results.is_empty() {
            self.log("No parameters found in the specified path");
        } else {
            self.log("Parameters fetched successfully");
        }
        Ok(results)
    }

    pub async fn get_set_value(
        &mut self,
        path: &str,
    ) -> Result<String, RusotoError<rusoto_ssm::GetParameterError>> {
        self.log(format!("Fetching parameter: {}", path).as_str());

        let request = GetParameterRequest {
            name: path.to_string(),
            with_decryption: Some(true),
            ..Default::default()
        };

        self.log(format!("Fetching parameter: {}", path).as_str());
        let result = self.client.get_parameter(request).await?;

        if let Some(param) = result.parameter {
            if let Some(value) = param.value {
                self.values.insert(path.to_string(), value.clone());

                let base_path = self.get_sanitized_base_path();
                let values_file_path = self.get_file_path(&base_path, "values");
                let path_exists = self.parameters.contains_key(path);

                let encrypted_value = self.encryption.encrypt_value(&value);

                if !path_exists {
                    match self.update_all(path, value.to_string()).await {
                        Ok(_) => {
                            self.log(format!("Added parameter: {}", path).as_str());
                        }
                        Err(e) => {
                            self.log(format!("Error adding parameter: {}", e).as_str());
                        }
                    }
                } else {
                    replace_first_line_containing(
                        &values_file_path,
                        path,
                        format!("{}: {}", path, encrypted_value).as_str(),
                    )
                    .unwrap_or_default();
                }

                self.log(format!("Updated parameter: {}", path).as_str());
                return Ok(value);
            }
        }

        self.log(format!("Parameter not found: {}", path).as_str());
        Ok("".to_string())
    }

    fn add_commands(&self, paths_map: &mut HashMap<String, Vec<String>>) {
        paths_map.insert("set".to_string(), Vec::new());
        paths_map.insert("select".to_string(), Vec::new());
        paths_map.insert("selected".to_string(), Vec::new());
        paths_map.insert("insert".to_string(), Vec::new());
        paths_map.insert("search".to_string(), Vec::new());
        paths_map.insert("refresh".to_string(), Vec::new());
        paths_map.insert("reload".to_string(), Vec::new());
        paths_map.insert("reloads".to_string(), Vec::new());
        paths_map.insert("reload-by-path".to_string(), Vec::new());
        paths_map.insert("reload-by-paths".to_string(), Vec::new());
        paths_map.insert("reload-paths".to_string(), Vec::new());
        paths_map.insert("exit".to_string(), Vec::new());
        paths_map.insert("secret-get".to_string(), Vec::new());
        paths_map.insert("secret-set".to_string(), Vec::new());
        paths_map.insert("secret-create".to_string(), Vec::new());
        paths_map.insert("secret-list".to_string(), Vec::new());
    }

    pub async fn load_parameters(
        &mut self,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.parameters.clear();
        self.values.clear();

        let mut paths_map: HashMap<String, Vec<String>> = HashMap::new();
        let mut values_d: HashMap<String, String> = HashMap::new();

        paths_map.insert(self.base_path.clone(), Vec::new());
        self.add_commands(&mut paths_map);

        let mut next_token: Option<String> = None;
        let mut is_parameters_loaded = false;
        let mut is_values_loaded = false;

        if !self.refresh {
            self.log("Checking for existing parameters and values files...");
            let base_path = self.base_path.replace('/', "_");

            if let Err(e) = self.load_parameters_from_file(base_path.as_str(), &mut paths_map) {
                self.log(format!("Error loading parameters from file: {}", e).as_str());
            } else {
                is_parameters_loaded = true;
            }

            if let Err(e) = self.load_values_from_file(base_path.as_str(), &mut values_d) {
                // A missing file just means nothing is cached yet. A wrong key must stop here.
                if e.is::<DecryptError>() {
                    return Err(e);
                }
                self.log(format!("Error loading values from file: {}", e).as_str());
            } else {
                is_values_loaded = true;
            }

            // Merge all other parameter/value/secret caches from the store directory so
            // that the completion tree is always complete regardless of which
            // base path was used when each cache was built.
            if let Ok(entries) = std::fs::read_dir(&self.store_dir) {
                let primary_params = format!("parameters_{}.txt", base_path);
                let primary_values = format!("values_{}.txt", base_path);
                for entry in entries.flatten() {
                    let fname = entry.file_name();
                    let fname = fname.to_string_lossy();
                    if fname == primary_params || fname == primary_values {
                        continue; // already loaded
                    }
                    if fname.starts_with("parameters_") && fname.ends_with(".txt") {
                        let stem = fname
                            .trim_start_matches("parameters_")
                            .trim_end_matches(".txt");
                        let _ = self.load_parameters_from_file(stem, &mut paths_map);
                        self.log(format!("Merged cache: {}", fname).as_str());
                    } else if fname.starts_with("values_") && fname.ends_with(".txt") {
                        let stem = fname
                            .trim_start_matches("values_")
                            .trim_end_matches(".txt");
                        if let Err(e) = self.load_values_from_file(stem, &mut values_d) {
                            eprintln!("Warning: skipped a cache file. {}", e);
                        }
                    }
                }
            }

            // Always load secrets cache so secret names are available for tab completion.
            self.load_secrets_from_cache();

            if is_parameters_loaded && is_values_loaded {
                self.log("Parameters and values loaded from file");
                self.log(
                    format!(
                        "Loaded {} parameter paths and {} values",
                        paths_map.len(),
                        values_d.len(),
                    )
                    .as_str(),
                );

                self.parameters = paths_map;
                self.values = values_d;
                return Ok(());
            }
        }

        self.log(
            format!(
                "Loading parameters from AWS Parameter Store from path {} ...",
                self.base_path
            )
            .as_str(),
        );

        let mut total = 0;

        loop {
            let request = GetParametersByPathRequest {
                path: self.base_path.clone(),
                recursive: Some(true),
                parameter_filters: None,
                next_token: next_token.clone(),
                max_results: Some(10),
                with_decryption: Some(true),
            };

            let result = self.client.get_parameters_by_path(request).await?;

            if result.parameters.is_none() {
                break;
            }

            let len = result.parameters.as_ref().map_or(0, |p| p.len());
            self.log(format!("Fetched {} parameters", len).as_str());
            total += len;
            self.log(format!("Total parameters fetched: {}", total).as_str());

            // Consume params so name/value are owned Strings — no clone needed
            if let Some(params) = result.parameters {
                for param in params {
                    if let (Some(name), Some(value)) = (param.name, param.value) {
                        Self::process_parameter_path(&name, &mut paths_map);
                        values_d.insert(name, value);
                    }
                }
            }

            next_token = result.next_token;
            if next_token.is_none() {
                break;
            }
        }

        // Move into self first, then write from self — no clone
        self.parameters = paths_map;
        self.values = values_d;

        let base_path = self.base_path.replace('/', "_");

        self.log("Writing parameters and values to file...");
        self.write_parameters_to_file(&base_path, &self.parameters)?;
        self.write_values_to_file(&base_path, &self.values)?;

        self.log(format!("Loaded {} parameter paths", self.parameters.len()).as_str());
        self.load_secrets_from_cache();
        Ok(())
    }

    fn wrong_key(file: &str, name: &str) -> DecryptError {
        DecryptError(format!(
            "Cannot decrypt the cached value of {} in {}. DAPS_ENCRYPTION_KEY is probably not \
             the key this cache was written with. Set the original key, or delete that file \
             and run `daps refresh`.",
            name, file
        ))
    }

    /// Encrypts any plain-text values left in the cache. Values already encrypted with the
    /// current key are kept; if one uses another key, nothing is changed.
    pub async fn migrate_encryption(&self) -> Result<(), Box<dyn std::error::Error>> {
        let base_path = self.get_sanitized_base_path();
        let file_path = self.get_file_path(&base_path, "values");

        if !std::path::Path::new(&file_path).exists() {
            return Ok(());
        }

        let file = File::open(&file_path)?;
        let reader = BufReader::new(file);
        let mut lines = Vec::new();

        for line in reader.lines() {
            let line = line?;
            // Parameter names cannot contain ':', but plain-text values can.
            if let Some((key, value)) = line.split_once(':') {
                let (key, value) = (key.trim(), value.trim());
                let encrypted = if value.starts_with("encrypted(") {
                    self.encryption.encrypt_value(&self.encryption.decrypt_value(value)?)
                } else if self.encryption.decrypt_value(value).is_ok() {
                    value.to_string() // already encrypted with this key
                } else if looks_encrypted(value) {
                    return Err(Self::wrong_key(&file_path, key).into());
                } else {
                    self.encryption.encrypt_value(value)
                };
                lines.push(format!("{}: {}", key, encrypted));
            }
        }

        let mut file = open_private(&file_path, false)?;
        for line in lines {
            writeln!(file, "{}", line)?;
        }

        self.log("Migration completed");
        Ok(())
    }

    pub fn load_parameters_from_file(
        &self,
        base_path: &str,
        paths_map: &mut HashMap<String, Vec<String>>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let store_dir = &self.store_dir;
        let file_path = if cfg!(target_os = "windows") {
            format!("{}\\parameters_{}.txt", store_dir, base_path)
        } else {
            format!("{}/parameters_{}.txt", store_dir, base_path)
        };

        self.log(format!("Loading parameters from file: {}", file_path).as_str());
        let file = File::open(file_path)?;
        let reader = io::BufReader::new(file);

        paths_map.insert(self.base_path.clone(), Vec::new());

        for line in reader.lines() {
            let line = line?;
            if line.contains(':') {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() == 2 {
                    let path = parts[0].trim();
                    Self::process_parameter_path(path, paths_map);
                }
            }
        }

        self.log("Parameters loaded from file");
        Ok(())
    }

    pub fn load_values_from_file(
        &self,
        base_path: &str,
        values_map: &mut HashMap<String, String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let store_dir = &self.store_dir;
        let file_path = if cfg!(target_os = "windows") {
            format!("{}\\values_{}.txt", store_dir, base_path)
        } else {
            format!("{}/values_{}.txt", store_dir, base_path)
        };

        self.log(format!("Loading values from file: {}", file_path).as_str());
        let file = File::open(&file_path)?;
        let reader = io::BufReader::new(file);
        // Collected separately so that a file with a bad value adds nothing.
        let mut loaded = HashMap::new();

        for line in reader.lines() {
            let line = line?;
            if line.contains(':') {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() == 2 {
                    let key = parts[0].trim().to_owned();
                    let value = parts[1].trim().to_owned();
                    let plain = self
                        .encryption
                        .decrypt_value(&value)
                        .map_err(|_| Self::wrong_key(&file_path, &key))?;
                    loaded.insert(key, plain);
                }
            }
        }
        values_map.extend(loaded);
        Ok(())
    }

    pub fn write_values_to_file(
        &self,
        base_path: &str,
        values: &HashMap<String, String>,
    ) -> io::Result<()> {
        self.log("Writing values to file...");
        self.log(format!("Len of values: {}", values.len()).as_str());

        let store_dir = &self.store_dir;
        let file_path = if cfg!(target_os = "windows") {
            format!("{}\\values_{}.txt", store_dir, base_path)
        } else {
            format!("{}/values_{}.txt", store_dir, base_path)
        };

        self.log(format!("File path: {}", file_path).as_str());

        let mut file = open_private(&file_path, false)?;
        for (key, value) in values.iter() {
            let encrypted_value = self.encryption.encrypt_value(value);
            writeln!(file, "{}: {}", key, encrypted_value)?;
        }

        self.log("Values written to file");
        Ok(())
    }

    pub fn write_parameters_to_file(
        &self,
        base_path: &str,
        parameters: &HashMap<String, Vec<String>>,
    ) -> io::Result<()> {
        self.log("Writing parameters to file...");
        self.log(format!("Len of parameters: {}", parameters.len()).as_str());

        let store_dir = &self.store_dir;
        let file_path = if cfg!(target_os = "windows") {
            format!("{}\\parameters_{}.txt", store_dir, base_path)
        } else {
            format!("{}/parameters_{}.txt", store_dir, base_path)
        };

        let mut file = open_private(&file_path, false)?;
        for (path, children) in parameters.iter() {
            writeln!(file, "{}: {:?}", path, children)?;
        }

        self.log("Parameters written to file");
        Ok(())
    }

    pub fn process_parameter_path(
        full_path: &str,
        paths_map: &mut HashMap<String, Vec<String>>,
    ) {
        paths_map.entry("/".to_string()).or_default();

        let path_parts: Vec<&str> = full_path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let mut current_path = "/".to_string();

        for part in path_parts {
            paths_map
                .entry(current_path.clone())
                .or_default()
                .push(part.to_string());

            if current_path.ends_with('/') {
                current_path.push_str(part);
            } else {
                current_path.push('/');
                current_path.push_str(part);
            }

            paths_map.entry(current_path.clone()).or_default();
        }
    }

    pub fn get_completions(&self, path: &str) -> Vec<String> {
        if path.to_lowercase().starts_with("set") {
            let selected = self.metadata.get("selected").map(|s| s.as_str()).unwrap_or("");
            let val = self.values.get(selected).map(|s| s.as_str()).unwrap_or("");
            return vec![format!("set {}", val)];
        }

        if path.to_lowercase().starts_with("insert") {
            let selected = self.metadata.get("selected").map(|s| s.as_str()).unwrap_or("");
            let val = self.values.get(selected).map(|s| s.as_str()).unwrap_or("");
            return vec![format!("insert {}:{}:{}", selected, val, "String")];
        }

        // `secret-get <partial>` / `secret-set <partial>` → complete from cached secret names.
        let lower = path.to_lowercase();
        if lower.starts_with("secret-get ") || lower.starts_with("secret-set ") {
            let cmd_end = path.find(' ').unwrap_or(path.len());
            let cmd = &path[..cmd_end];
            let partial = path[cmd_end + 1..].trim().to_lowercase();
            let mut matches: Vec<String> = self
                .secrets
                .keys()
                .filter(|name| name.to_lowercase().starts_with(&partial))
                .map(|name| format!("{} {}", cmd, name))
                .collect();
            matches.sort();
            return matches;
        }

        // `secret-list <partial>` → suggest cached secret names as filter substrings.
        if lower.starts_with("secret-list ") {
            let partial = path["secret-list ".len()..].trim().to_lowercase();
            let mut matches: Vec<String> = self
                .secrets
                .keys()
                .filter(|name| name.to_lowercase().contains(&partial))
                .map(|name| format!("secret-list {}", name))
                .collect();
            matches.sort();
            return matches;
        }

        if !path.starts_with('/') {
            return Vec::new();
        }

        let parameters = &self.parameters;

        // Determine (lookup_path, prefix) for the completion query.
        //
        // Three cases:
        //  1. path ends with '/'        → list children of the trimmed path (empty prefix)
        //  2. path exactly matches a node with children → descend into those children
        //  3. otherwise                 → look up parent, filter by the trailing segment
        let (lookup_path, prefix): (String, String) = if path.ends_with('/') {
            let parent = path.trim_end_matches('/');
            let parent = if parent.is_empty() { "/" } else { parent };
            (parent.to_string(), String::new())
        } else if parameters.contains_key(path) {
            // Exact node match: descend into children (empty prefix = show all children)
            (path.to_string(), String::new())
        } else {
            let last_slash = path.rfind('/').unwrap_or(0);
            if last_slash == 0 {
                ("/".to_string(), path[1..].to_string())
            } else {
                (path[..last_slash].to_string(), path[last_slash + 1..].to_string())
            }
        };

        parameters
            .get(&lookup_path)
            .map(|children| {
                let mut seen = std::collections::HashSet::new();
                children
                    .iter()
                    .filter(|child| {
                        child.to_lowercase().starts_with(&prefix.to_lowercase())
                            && seen.insert(child.to_lowercase())
                    })
                    .map(|child| {
                        if lookup_path == "/" {
                            format!("/{}", child)
                        } else {
                            format!("{}/{}", lookup_path, child)
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn log(&self, message: &str) {
        if self.verbose {
            println!("{}", message);
        }
    }

    // ── Secrets Manager ──────────────────────────────────────────────────────

    fn secrets_cache_file(&self) -> String {
        let base = self.get_sanitized_base_path();
        self.get_file_path(&base, "secrets")
    }

    /// Load secrets from the on-disk cache into `self.secrets`.
    pub fn load_secrets_from_cache(&mut self) {
        let path = self.secrets_cache_file();
        if let Ok(file) = File::open(&path) {
            let mut skipped = 0;
            for line in BufReader::new(file).lines().flatten() {
                if let Some(colon) = line.find(": ") {
                    let name = line[..colon].to_string();
                    let enc = &line[colon + 2..];
                    match self.encryption.decrypt_value(enc) {
                        Ok(value) => {
                            self.secrets.insert(name, value);
                        }
                        Err(_) => skipped += 1,
                    }
                }
            }
            if skipped > 0 {
                eprintln!(
                    "Warning: skipped {} cached secret(s) in {} that DAPS_ENCRYPTION_KEY cannot \
                     decrypt. Fetch them again with `daps secret-get NAME`.",
                    skipped, path
                );
            }
        }
    }

    /// Persist a single secret to the cache file.
    fn cache_secret(&self, name: &str, value: &str) -> Result<(), Box<dyn std::error::Error>> {
        let path = self.secrets_cache_file();
        let encrypted = self.encryption.encrypt_value(value);
        // Replace existing line or append.
        if std::path::Path::new(&path).exists() {
            if let Ok(contents) = fs::read_to_string(&path) {
                if contents.contains(name) {
                    replace_first_line_containing(
                        &path,
                        name,
                        &format!("{}: {}", name, encrypted),
                    )?;
                    return Ok(());
                }
            }
        }
        let mut file = open_private(&path, true)?;
        writeln!(file, "{}: {}", name, encrypted)?;
        Ok(())
    }

    /// Fetch a secret value from Secrets Manager, cache it, return plain text.
    pub async fn get_secret(
        &mut self,
        name: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        self.log(&format!("Fetching secret: {}", name));
        let req = GetSecretValueRequest {
            secret_id: name.to_string(),
            version_id: None,
            version_stage: None,
        };
        let resp = self.secrets_client.get_secret_value(req).await?;
        let value = resp
            .secret_string
            .or_else(|| {
                resp.secret_binary
                    .map(|b| base64::encode(b))
            })
            .unwrap_or_default();
        self.secrets.insert(name.to_string(), value.clone());
        self.cache_secret(name, &value)?;
        Ok(value)
    }

    /// Update an existing secret's value in Secrets Manager and cache.
    pub async fn set_secret(
        &mut self,
        name: &str,
        value: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.log(&format!("Updating secret: {}", name));
        let req = PutSecretValueRequest {
            secret_id: name.to_string(),
            secret_string: Some(value.to_string()),
            ..Default::default()
        };
        self.secrets_client.put_secret_value(req).await?;
        self.secrets.insert(name.to_string(), value.to_string());
        self.cache_secret(name, value)?;
        Ok(())
    }

    /// Create a new secret in Secrets Manager and cache it.
    pub async fn create_secret(
        &mut self,
        name: &str,
        value: &str,
        description: Option<String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.log(&format!("Creating secret: {}", name));
        let req = CreateSecretRequest {
            name: name.to_string(),
            secret_string: Some(value.to_string()),
            description,
            ..Default::default()
        };
        self.secrets_client.create_secret(req).await?;
        self.secrets.insert(name.to_string(), value.to_string());
        self.cache_secret(name, value)?;
        Ok(())
    }

    /// List secrets from Secrets Manager (names + descriptions only; values not fetched).
    /// Optionally filter by a name substring.
    pub async fn list_secrets_from_aws(
        &self,
        filter: Option<&str>,
    ) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
        self.log("Listing secrets from Secrets Manager");
        let mut results: Vec<(String, String)> = Vec::new();
        let mut next_token: Option<String> = None;

        loop {
            let req = ListSecretsRequest {
                next_token: next_token.clone(),
                max_results: Some(100),
                ..Default::default()
            };
            let resp = self.secrets_client.list_secrets(req).await?;

            if let Some(list) = resp.secret_list {
                for s in list {
                    let name = s.name.unwrap_or_default();
                    let desc = s.description.unwrap_or_default();
                    if let Some(f) = filter {
                        if !name.contains(f) {
                            continue;
                        }
                    }
                    results.push((name, desc));
                }
            }

            match resp.next_token {
                Some(t) => next_token = Some(t),
                None => break,
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("daps-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    }

    fn completer(store: &str, key: &str) -> ParameterCompleter {
        ParameterCompleter::new(
            Region::UsEast1,
            "/".to_string(),
            false,
            store.to_string(),
            false,
            Encryption::new(true, key.to_string()),
        )
    }

    /// Writes a cache holding /app/url and one secret.
    fn write_cache(store: &str, key: &str) {
        let mut c = completer(store, key);
        ParameterCompleter::process_parameter_path("/app/url", &mut c.parameters);
        c.values.insert("/app/url".to_string(), "http://x:1".to_string());
        c.write_parameters_to_file("_", &c.parameters).unwrap();
        c.write_values_to_file("_", &c.values).unwrap();
        c.cache_secret("s1", "hidden").unwrap();
    }

    #[tokio::test]
    async fn right_key_loads_and_wrong_key_stops() {
        let store = temp_store("load");
        write_cache(&store, "a");

        let mut good = completer(&store, "a");
        good.load_parameters().await.unwrap();
        assert_eq!(good.values["/app/url"], "http://x:1");
        assert_eq!(good.secrets["s1"], "hidden");

        let mut bad = completer(&store, "b");
        let err = bad.load_parameters().await.unwrap_err();
        assert!(err.is::<DecryptError>());
        assert!(err.to_string().contains("DAPS_ENCRYPTION_KEY"));
        assert!(bad.values.is_empty());
        bad.load_secrets_from_cache();
        assert!(bad.secrets.is_empty());
        fs::remove_dir_all(&store).unwrap();
    }

    #[tokio::test]
    async fn another_cache_with_a_different_key_is_skipped() {
        let store = temp_store("merge");
        write_cache(&store, "a");
        let other = completer(&store, "b");
        let values = HashMap::from([("/old/x".to_string(), "v".to_string())]);
        other.write_values_to_file("_old_", &values).unwrap();

        let mut c = completer(&store, "a");
        c.load_parameters().await.unwrap();
        assert_eq!(c.values.len(), 1);
        fs::remove_dir_all(&store).unwrap();
    }

    #[tokio::test]
    async fn migrate_encrypts_plain_text_once_and_refuses_a_wrong_key() {
        let store = temp_store("migrate");
        let c = completer(&store, "a");
        let file = c.get_file_path("_", "values");
        fs::write(&file, "/app/url: http://x:1\n").unwrap();

        c.migrate_encryption().await.unwrap();
        let first = fs::read_to_string(&file).unwrap();
        assert!(!first.contains("http"));
        c.migrate_encryption().await.unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), first);

        assert!(completer(&store, "b").migrate_encryption().await.is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), first);

        let mut values = HashMap::new();
        c.load_values_from_file("_", &mut values).unwrap();
        assert_eq!(values["/app/url"], "http://x:1");
        fs::remove_dir_all(&store).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cache_files_are_private_and_old_ones_are_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &str| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let store = temp_store("mode");
        write_cache(&store, "a");
        assert_eq!(mode(&store), 0o700);
        let files = ["parameters", "values", "secrets"].map(|t| format!("{}/{}__.txt", store, t));
        for f in &files {
            assert_eq!(mode(f), 0o600);
            fs::set_permissions(f, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let unrelated = format!("{}/notes.txt", store);
        fs::write(&unrelated, "").unwrap();
        fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o644)).unwrap();

        completer(&store, "a");
        for f in &files {
            assert_eq!(mode(f), 0o600);
        }
        assert_eq!(mode(&unrelated), 0o644);
        fs::remove_dir_all(&store).unwrap();
    }
}
