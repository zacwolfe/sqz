#!/usr/bin/env python3
"""
Deterministic corpus generator for sqz audit.
Generates ten fixture shapes into tests/fixtures/corpus/
"""
import os
import sys
import json
import hashlib

# Ensure deterministic output by setting a fixed seed
import random
random.seed(42)

def generate_api_json():
    """Generate nested API JSON fixture."""
    data = {
        "version": "1.0",
        "endpoints": [
            {"path": "/users", "method": "GET", "response": {"status": 200, "data": [{"id": i, "name": f"User{i}"} for i in range(10)]}},
            {"path": "/users", "method": "POST", "response": {"status": 201, "data": {"id": 10, "name": "NewUser"}}},
            {"path": "/users/10", "method": "PUT", "response": {"status": 200, "data": {"id": 10, "name": "UpdatedUser"}}},
            {"path": "/users/10", "method": "DELETE", "response": {"status": 204}},
        ],
        "metadata": {
            "timestamp": "2023-10-15T10:30:00Z",
            "version": "1.2.0",
            "description": "User management API specification with multiple endpoints and comprehensive response schemas."
        }
    }
    return json.dumps(data, indent=2)

def generate_cargo_test():
    """Generate cargo test output."""
    lines = [
        "running 10 tests",
        "test test_user_creation ... ok",
        "test test_user_retrieval ... ok",
        "test test_user_update ... ok",
        "test test_user_deletion ... ok",
        "test test_auth_success ... ok",
        "test test_auth_failure ... ok",
        "test test_permission_check ... ok",
        "test test_rate_limiting ... ok",
        "test test_cache_flush ... ok",
        "test test_database_connection ... ok",
        "",
        "test result: ok. 10 passed, 0 failed, 0 ignored"
    ]
    return "\n".join(lines)

def generate_docker_build():
    """Generate docker build output."""
    lines = [
        "Sending build context to Docker daemon  24.58kB",
        "Step 1/7 : FROM rust:1.60-slim",
        " ---> 1a2b3c4d5e6f",
        "Step 2/7 : WORKDIR /app",
        " ---> Using cache",
        " ---> 2b3c4d5e6f78",
        "Step 3/7 : COPY . .",
        " ---> Using cache",
        " ---> 3c4d5e6f7890",
        "Step 4/7 : RUN cargo build --release",
        " ---> Running in abcdef123456",
        "   Compiling serde_json v1.0.85",
        "   Compiling serde v1.0.136",
        "   Compiling sqz v0.1.0 (/app)",
        "    Finished release build",
        " ---> Using cache",
        " ---> 4d5e6f789012",
        "Step 5/7 : FROM debian:bullseye-slim",
        " ---> 5e6f78901234",
        "Step 6/7 : COPY --from=0 /app/target/release/sqz /usr/local/bin/sqz",
        " ---> Using cache",
        " ---> 6f7890123456",
        "Step 7/7 : CMD [\"sqz\"]",
        " ---> Using cache",
        " ---> 789012345678",
        "Successfully built abcdef123456",
        "Successfully tagged sqz:latest"
    ]
    return "\n".join(lines)

def generate_git_diff():
    """Generate multi-file git diff."""
    lines = [
        "diff --git a/src/main.rs b/src/main.rs",
        "index 1a2b3c4..5d6e7f8 100644",
        "--- a/src/main.rs",
        "+++ b/src/main.rs",
        "@@ -1,5 +1,5 @@",
        " fn main() {",
        "     println!(\"Hello, world!\");",
        "-    println!(\"This is a test\");",
        "+    println!(\"This is an updated test\");",
        " }",
        "",
        "diff --git a/src/lib.rs b/src/lib.rs",
        "index 2b3c4d5..6e7f8a9 100644",
        "--- a/src/lib.rs",
        "+++ b/src/lib.rs",
        "@@ -1,10 +1,10 @@",
        " pub fn hello() -> String {",
        "     \"Hello from lib\".to_string()",
        " }",
        "-pub fn goodbye() -> String {",
        "-    \"Goodbye from lib\".to_string()",
        "-}",
        "+pub fn goodbye() -> String {",
        "+    \"Goodbye from lib\".to_string()",
        "+}",
        " pub fn greet(name: &str) -> String {",
        "     format!(\"Hello, {}!\", name)",
        " }"
    ]
    return "\n".join(lines)

def generate_ls_la():
    """Generate ls -la output."""
    lines = [
        "total 48",
        "drwxr-xr-x  10 user  staff  320 Oct 15 14:30 .",
        "drwxr-xr-x   5 user  staff  160 Oct 15 10:15 ..",
        "-rw-r--r--   1 user  staff  128 Oct 15 10:15 .gitignore",
        "-rw-r--r--   1 user  staff  320 Oct 15 14:30 Cargo.lock",
        "-rw-r--r--   1 user  staff  256 Oct 15 14:30 Cargo.toml",
        "-rw-r--r--   1 user  staff  480 Oct 15 14:30 README.md",
        "drwxr-xr-x   3 user  staff   96 Oct 15 10:15 src",
        "drwxr-xr-x   2 user  staff   64 Oct 15 10:15 tests",
        "drwxr-xr-x   3 user  staff   96 Oct 15 10:15 target",
        "-rw-r--r--   1 user  staff  128 Oct 15 14:30 .env",
        "-rw-r--r--   1 user  staff  128 Oct 15 14:30 .env.local"
    ]
    return "\n".join(lines)

def generate_sql_migration():
    """Generate SQL migration."""
    lines = [
        "-- Migration: Add users table",
        "-- Date: 2023-10-15",
        "",
        "CREATE TABLE IF NOT EXISTS users (",
        "    id INTEGER PRIMARY KEY AUTOINCREMENT,",
        "    username VARCHAR(50) UNIQUE NOT NULL,",
        "    email VARCHAR(100) UNIQUE NOT NULL,",
        "    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,",
        "    updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP",
        ");",
        "",
        "-- Add indexes for better performance",
        "CREATE INDEX idx_users_username ON users(username);",
        "CREATE INDEX idx_users_email ON users(email);",
        "",
        "-- Insert initial data",
        "INSERT INTO users (username, email) VALUES",
        "    ('alice', 'alice@example.com'),",
        "    ('bob', 'bob@example.com');",
        "",
        "-- Add a new column for user preferences",
        "ALTER TABLE users ADD COLUMN preferences TEXT;",
        "",
        "-- Update existing records with default preferences",
        "UPDATE users SET preferences = '{}';"
    ]
    return "\n".join(lines)

def generate_npm_install():
    """Generate npm install output."""
    lines = [
        "npm WARN deprecated request@2.88.2: request has been deprecated, see https://github.com/request/request/issues/3142",
        "npm WARN deprecated har-validator@5.1.5: this library is no longer supported",
        "npm WARN deprecated uuid@3.4.0: Please upgrade to version 7 or higher",
        "",
        "+ @types/node@18.11.9",
        "+ @typescript-eslint/eslint-plugin@5.42.1",
        "+ @typescript-eslint/parser@5.42.1",
        "+ eslint@8.27.0",
        "+ typescript@4.8.4",
        "+ @types/jest@29.2.3",
        "+ jest@29.3.1",
        "",
        "added 256 packages, and audited 257 packages in 1m",
        "",
        "10 packages are looking for funding",
        "  run `npm fund` for details",
        "",
        "found 0 vulnerabilities"
    ]
    return "\n".join(lines)

def generate_pytest():
    """Generate pytest output."""
    lines = [
        "============================= test session starts =============================",
        "platform darwin -- Python 3.9.7, pytest-6.2.5, py-1.10.0, pluggy-0.13.1",
        "rootdir: /Users/user/project",
        "collected 5 items",
        "",
        "test_module.py::test_user_creation PASSED",
        "test_module.py::test_user_retrieval PASSED",
        "test_module.py::test_user_update PASSED",
        "test_module.py::test_user_deletion PASSED",
        "test_module.py::test_auth_success PASSED",
        "",
        "============================== 5 passed in 0.12s =============================="
    ]
    return "\n".join(lines)

def generate_server_log():
    """Generate server log output."""
    lines = [
        "2023-10-15T14:30:00.123Z INFO  Starting server on port 8080",
        "2023-10-15T14:30:00.125Z INFO  Listening for connections",
        "2023-10-15T14:30:00.130Z DEBUG Request from client 192.168.1.100",
        "2023-10-15T14:30:00.135Z INFO  Processing user authentication",
        "2023-10-15T14:30:00.140Z DEBUG Database query completed in 2ms",
        "2023-10-15T14:30:00.145Z INFO  User authenticated successfully",
        "2023-10-15T14:30:00.150Z DEBUG Request from client 192.168.1.101",
        "2023-10-15T14:30:00.155Z INFO  Processing data request",
        "2023-10-15T14:30:00.160Z DEBUG Cache hit for user data",
        "2023-10-15T14:30:00.165Z INFO  Data returned successfully",
        "2023-10-15T14:30:00.170Z DEBUG Request from client 192.168.1.102",
        "2023-10-15T14:30:00.175Z INFO  Processing error case",
        "2023-10-15T14:30:00.180Z WARN  Invalid API key provided",
        "2023-10-15T14:30:00.185Z ERROR  Authentication failed for user",
        "2023-10-15T14:30:00.190Z INFO  Server shutting down gracefully"
    ]
    return "\n".join(lines)

def generate_tsc():
    """Generate TypeScript compilation output."""
    lines = [
        "Compiling TypeScript files...",
        "src/main.ts:12:5 - error TS2322: Type 'string' is not assignable to type 'number'.",
        "  12 |     const result: number = 'invalid';",
        "       |     ~~~~~~",
        "       |     Type 'string' is not assignable to type 'number'.",
        "",
        "src/other.ts:25:10 - error TS2345: Argument of type 'string' is not assignable to parameter of type 'number'.",
        "  25 |     processValue('invalid');",
        "         |            ~~~~~~~~~~~~",
        "       |            This expression is not callable.",
        "",
        "Found 2 errors. Compilation failed.",
        "",
        "TypeScript compilation failed with 2 errors."
    ]
    return "\n".join(lines)

def generate_progress_cr():
    """Generate progress lines with carriage returns."""
    lines = []
    for i in range(100):
        progress = f"Processing file {i+1}/100"
        # Add carriage return to simulate progress bar
        lines.append(f"{progress}\r")
    return "".join(lines)

def main():
    """Main function to generate corpus."""
    fixtures_dir = "tests/fixtures/corpus"
    
    # Create the directory if it doesn't exist
    os.makedirs(fixtures_dir, exist_ok=True)
    
    # Dictionary of fixture generators
    generators = {
        "api.json": generate_api_json,
        "cargo_test.txt": generate_cargo_test,
        "docker_build.txt": generate_docker_build,
        "git_diff_multi.txt": generate_git_diff,
        "ls_la.txt": generate_ls_la,
        "sql_migration.txt": generate_sql_migration,
        "npm_install.txt": generate_npm_install,
        "pytest.txt": generate_pytest,
        "server_log.txt": generate_server_log,
        "tsc.txt": generate_tsc,
        "progress_cr.txt": generate_progress_cr
    }
    
    # Generate each fixture
    for filename, generator in generators.items():
        filepath = os.path.join(fixtures_dir, filename)
        content = generator()
        with open(filepath, 'w') as f:
            f.write(content)
        
        # Print file sizes for verification
        size = len(content)
        print(f"{filename}: {size} bytes")

if __name__ == "__main__":
    main()