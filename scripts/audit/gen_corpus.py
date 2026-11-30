#!/usr/bin/env python3
"""
Deterministic corpus generator for sqz audit.
Generates eleven fixture shapes into tests/fixtures/corpus/
"""
import os
import sys
import json
import random

# Ensure deterministic output by setting a fixed seed
random.seed(42)

def generate_api_json():
    """Generate nested API JSON fixture."""
    # Generate larger content to reach 12000-30000 bytes
    data = {
        "version": "1.0",
        "endpoints": [],
        "metadata": {
            "timestamp": "2023-10-15T10:30:00Z",
            "version": "1.2.0",
            "description": "User management API specification with multiple endpoints and comprehensive response schemas."
        }
    }
    
    # Create a larger set of endpoints
    for i in range(1000):  # Generate more endpoints to increase size
        data["endpoints"].append({
            "path": f"/users/{i}",
            "method": "GET", 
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
        })
    
    # Repeat the content to make it larger
    content = json.dumps(data, indent=2)
    # Make it even larger by repeating parts
    repeated_content = content * 50  # Repeat enough times to get to desired range
    
    # Ensure it meets the size requirement
    while len(repeated_content) < 12000:
        repeated_content = repeated_content * 2
    
    return repeated_content[:random.randint(12000, 30000)]

def generate_cargo_test():
    """Generate cargo test output."""
    # Generate more lines to make it larger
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
    
    # Add more tests to make it larger
    for i in range(1000):  # Generate additional tests
        lines.append(f"test test_functionality_{i} ... ok")
    
    lines.extend([
        "",
        "test result: ok. 10 passed, 0 failed, 0 ignored"
    ])
    
    content = "\n".join(lines)
    
    # Ensure it meets the size requirement
    while len(content) < 12000:
        content = content * 2
    
    return content[:random.randint(12000, 30000)]

def generate_docker_build():
    """Generate docker build output."""
    # Generate more lines to make it larger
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
    for i in range(500):  # Add more compilation lines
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
    
    # Ensure it meets the size requirement
    while len(content) < 12000:
        content = content * 2
    
    return content[:random.randint(12000, 30000)]

def generate_git_diff():
    """Generate multi-file git diff."""
    lines = []
    
    # Generate multiple files with more content
    for file_num in range(100):  # More files
        lines.append(f"diff --git a/src/file_{file_num}.rs b/src/file_{file_num}.rs")
        lines.append("index 1a2b3c4..5d6e7f8 100644")
        lines.append(f"--- a/src/file_{file_num}.rs")
        lines.append(f"+++ b/src/file_{file_num}.rs")
        lines.append("@@ -1,5 +1,5 @@")
        
        # Add more content to each file
        for i in range(100):  # More lines per file
            if random.choice([True, False]):
                lines.append(f"-    println!(\"Old line {i}\");")
                lines.append(f"+    println!(\"New line {i}\");")
            else:
                lines.append(f"     println!(\"Unchanged line {i}\");")
        
        lines.append("")

    content = "\n".join(lines)
    
    # Ensure it meets the size requirement
    while len(content) < 12000:
        content = content * 2
    
    return content[:random.randint(12000, 30000)]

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
    for i in range(1000):  # More files
        lines.append(f"-rw-r--r--   1 user  staff  {random.randint(100, 1000)} Oct 15 14:30 file_{i}.txt")
    
    content = "\n".join(lines)
    return content[:random.randint(12000, 30000)]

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
    for i in range(1000):  # More entries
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
    return content[:random.randint(12000, 30000)]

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
    for i in range(1000):  # More packages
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
    return content[:random.randint(12000, 30000)]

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
    for i in range(1000):  # More tests
        lines.append(f"test_module.py::test_functionality_{i} PASSED")
    
    lines.extend([
        "",
        "============================== 5 passed in 0.12s =============================="
    ])
    
    content = "\n".join(lines)
    return content[:random.randint(12000, 30000)]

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
    for i in range(1000):  # More log entries
        lines.append(f"2023-10-15T14:30:{i+30:02d}.{random.randint(100, 999)}Z INFO  Generated log entry {i}")
    
    content = "\n".join(lines)
    return content[:random.randint(12000, 30000)]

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
    for i in range(1000):  # More errors
        lines.append(f"src/file_{i}.ts:{random.randint(1, 50)}:{random.randint(1, 50)} - error TS2345: Argument of type 'string' is not assignable to parameter of type 'number'.")
        lines.append(f"  {random.randint(1, 50)} |     processValue('invalid');")
        lines.append("         |            ~~~~~~~~~~~~")
        lines.append("       |            This expression is not callable.")
        lines.append("")
    
    content = "\n".join(lines)
    
    # Ensure it meets the size requirement
    while len(content) < 12000:
        content = content * 2
    
    return content[:random.randint(12000, 30000)]

def generate_progress_cr():
    """Generate progress lines with carriage returns."""
    lines = []
    # Generate more progress entries to make it larger
    for i in range(1000):  # More entries
        progress = f"Processing file {i+1}/1000"
        # Add carriage return to simulate progress bar
        lines.append(f"{progress}\r")
    
    content = "".join(lines)
    # Ensure it's within range
    if len(content) < 12000:
        # If not large enough, repeat the content
        content = content * (12000 // len(content) + 1)
    return content[:random.randint(12000, 30000)]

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
        
        # Enforce the range and fail loudly if not within bounds
        size = len(content)
        if not 12000 <= size <= 30000:
            sys.exit(f"{filename}: {size} bytes, outside the 12000-30000 range")
        
        with open(filepath, 'w') as f:
            f.write(content)
        
        # Print file sizes for verification
        print(f"{filename}: {size} bytes")

if __name__ == "__main__":
    main()