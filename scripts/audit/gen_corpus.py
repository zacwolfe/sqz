#!/usr/bin/env python3
"""
Deterministic corpus generator for sqz audit.
Generates eleven fixture shapes into tests/fixtures/corpus/
"""
import os
import sys
import json
import random
import argparse

# Ensure deterministic output by setting a fixed seed
random.seed(42)


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--out",
        default="tests/fixtures/corpus",
        help="directory to write fixtures into (default: %(default)s)",
    )
    return parser.parse_args(argv)


def generate_api_json():
    """Generate valid, non-repetitive API JSON fixture."""
    # Create a realistic API structure
    endpoints = []
    for i in range(25):  # Adjusted number to get closer to target size
        endpoint = {
            "path": f"/api/v1/users/{i}",
            "method": random.choice(["GET", "POST", "PUT", "DELETE"]), 
            "response": {
                "status": 200, 
                "data": {
                    "id": i, 
                    "name": f"User{i}", 
                    "email": f"user{i}@example.com",
                    "profile": {
                        "bio": f"This is the profile description for user {i}. It contains detailed information about their interests, work, and personal details that spans multiple lines to increase the file size.",
                        "location": f"Location {i % 10}",
                        "preferences": {
                            "theme": random.choice(["light", "dark", "auto"]),
                            "language": random.choice(["en", "es", "fr", "de", "ja", "zh"]),
                            "notifications": random.choice([True, False])
                        }
                    }
                }
            }
        }
        # Add some variation in the data
        if i % 3 == 0:
            endpoint["path"] = f"/api/v2/admin/{i}"
        elif i % 5 == 0:
            endpoint["method"] = "PATCH"
        
        endpoints.append(endpoint)
    
    data = {
        "version": "1.0",
        "endpoints": endpoints,
        "metadata": {
            "timestamp": "2023-10-15T10:30:00Z",
            "version": "1.2.0",
            "description": "User management API specification with multiple endpoints and comprehensive response schemas."
        }
    }
    
    # Create one valid JSON document
    content = json.dumps(data, indent=2)
    
    # Ensure it's within the required size range (this will be adjusted to fit)
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"api.json: {len(content)} bytes, outside the 12000-30000 range")
    
    return content + "\n"  # Return with newline


def generate_cargo_test():
    """Generate cargo test output."""
    # Generate a single coherent output with sufficient lines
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
    ]
    
    # Add more distinct tests to reach target size
    for i in range(500):  # Generate many more distinct tests
        lines.append(f"test test_functionality_{i} ... ok")
    
    lines.extend([
        "",
        "test result: ok. 10 passed, 0 failed, 0 ignored"
    ])
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"cargo_test.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


def generate_docker_build():
    """Generate docker build output."""
    # Generate a single coherent output with sufficient lines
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
    ]
    
    # Add more compilation steps
    for i in range(500):  # Generate many more distinct compilation steps
        lines.append(f"   Compiling module_{i} v1.0.{i}")
    
    lines.extend([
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
    ])
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"docker_build.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


def _file_block(path, body):
    """Helper to create a file block with diff header."""
    return [
        f"diff --git a/{path} b/{path}",
        "index 1a2b3c4..5d6e7f8 100644",
        f"--- a/{path}",
        f"+++ b/{path}",
        f"@@ -1,{len(body)} +1,{len(body)} @@",
        *body,
        "",
    ]


def generate_git_diff():
    """Multi-file diff with a byte-identical hunk in three files.

    `collapse_identical_diff_files` folds only when the changed-file
    bodies match byte for byte, so the shared block is a literal.
    """
    # Shared body that will be identical across 3 files to enable folding
    SHARED_BODY = [
        "     let total = items.len();",
        "     let mut sum_cents = 0;",
        "-    for item in items {",
        "-    sum_cents += item.amount_cents;",
        "-    }",
        "+    for item in &items {",
        "+    sum_cents += item.amount_cents;",
        "+    }",
        "     if sum_cents <= 0 {",
        "         return Err(Error::Empty);",
        "     }",
        "     sum_cents",
    ]

    lines = []
    
    # Three files with identical hunk content to enable folding
    for path in ("src/report.rs", "src/summary.rs", "src/totals.rs"):
        lines.extend(_file_block(path, SHARED_BODY))
        
    # Add more varied files with different content
    for i in range(40):  # Generate 40 more varied files to reach size target
        body = [
            f"     const LIMIT_{i}: usize = {10 + i};",
            f"-    fn handler_{i}(v: usize) -> usize {{ v + {i} }}",
            f"+    fn handler_{i}(v: usize) -> usize {{ v + {i + 1} }}",
            f"     fn other_{i}(v: usize) -> usize {{ v * {2 + i} }}",
            f"     fn last_{i}(v: usize) -> usize {{ v - {i} }}",
            f"     fn tail_{i}(v: usize) -> usize {{ v / {i + 1} }}",
            "",
        ]
        lines.extend(_file_block(f"src/extra_{i}.rs", body))
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"git_diff_multi.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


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
    
    # Add more entries
    for i in range(500):  # Generate more distinct entries
        lines.append(f"-rw-r--r--   1 user  staff  {random.randint(100, 1000)} Oct 15 14:30 file_{i}.txt")
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"ls_la.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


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
    ]
    
    # Add more entries to make it larger
    for i in range(500):  # Generate more distinct entries
        lines.append(f"    ('user_{i}', 'user{i}@example.com'),")
    
    # Remove the last comma and add semicolon
    lines[-1] = lines[-1].rstrip(',') + ';'
    
    # Add more SQL commands
    lines.extend([
        "",
        "-- Add a new column for user preferences",
        "ALTER TABLE users ADD COLUMN preferences TEXT;",
        "",
        "-- Update existing records with default preferences",
        "UPDATE users SET preferences = '{}';"
    ])
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"sql_migration.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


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
    ]
    
    # Add more packages
    for i in range(1000):  # Generate more distinct packages to make it larger
        lines.append(f"+ package-{i}@1.0.{i}")
    
    lines.extend([
        "",
        "added 256 packages, and audited 257 packages in 1m",
        "",
        "10 packages are looking for funding",
        "  run `npm fund` for details",
        "",
        "found 0 vulnerabilities"
    ])
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"npm_install.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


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
    ]
    
    # Add more tests
    for i in range(500):  # Generate more distinct tests
        lines.append(f"test_module.py::test_functionality_{i} PASSED")
    
    lines.extend([
        "",
        "============================== 5 passed in 0.12s =============================="
    ])
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"pytest.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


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
    
    # Add more log entries
    for i in range(500):  # Generate more distinct log entries
        lines.append(f"2023-10-15T14:30:{i+30:02d}.{random.randint(100, 999)}Z INFO  Generated log entry {i}")
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"server_log.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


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
    
    # Add more error lines
    for i in range(100):  # Generate even fewer distinct error lines to keep within size limits
        lines.append(f"src/file_{i}.ts:{random.randint(1, 50)}:{random.randint(1, 50)} - error TS2345: Argument of type 'string' is not assignable to parameter of type 'number'.")
        lines.append(f"  {random.randint(1, 50)} |     processValue('invalid');")
        lines.append("         |            ~~~~~~~~~~~~")
        lines.append("       |            This expression is not callable.")
        lines.append("")
    
    content = "\n".join(lines)
    
    # Ensure it's within the required size range
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"tsc.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


def generate_progress_cr():
    """Generate progress lines with complete frames ending at 100%."""
    lines = []
    # Generate progress entries (no partial frames, final frame at 100%)
    total = 500  # Increased from 1000 to make content larger
    for i in range(total):
        pct = (i + 1) * 100 // total
        lines.append(f"Processing file {i+1}/{total} [{pct}%]\r")
    
    content = "".join(lines)
    
    # Convert carriage returns to newlines as corpus tooling does
    content = content.replace('\r', '\n')
    
    # Ensure it's within range (12000-30000 bytes)
    if not (12000 <= len(content) <= 30000):
        raise AssertionError(f"progress_cr.txt: {len(content)} bytes, outside the 12000-30000 range")
    
    return content


def main(argv=None):
    args = parse_args(argv)
    fixtures_dir = args.out
    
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
        print(f"{filename}: {len(content)} bytes")


if __name__ == "__main__":
    sys.exit(main())