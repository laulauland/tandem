//! OpenAPI 3.1 document for the Forge control plane and repository API.

use serde_json::Value;

const OPENAPI_JSON: &str = r##"{
        "openapi": "3.1.0",
        "info": {
            "title": "Tandem Forge API",
            "version": "",
            "description": "Self-hosted Forge control plane and jj repository API."
        },
        "paths": {
            "/healthz": {
                "get": {
                    "operationId": "healthz",
                    "summary": "Liveness probe",
                    "responses": {
                        "200": {
                            "description": "Server is healthy",
                            "content": {
                                "text/plain": {
                                    "schema": {"type": "string", "example": "ok\n"}
                                }
                            }
                        }
                    }
                }
            },
            "/readyz": {
                "get": {
                    "operationId": "readyz",
                    "summary": "Readiness probe: can this host read the bucket and accept writes",
                    "responses": {
                        "200": {
                            "description": "Host is ready",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/Readiness"}
                                }
                            }
                        },
                        "503": {
                            "description": "Host is not ready; the body has the reasons",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/Readiness"}
                                }
                            }
                        }
                    }
                }
            },
            "/metrics": {
                "get": {
                    "operationId": "metrics",
                    "summary": "Prometheus metrics; needs admin authority on every repository",
                    "responses": {
                        "200": {
                            "description": "Prometheus text format",
                            "content": {
                                "text/plain": {
                                    "schema": {"type": "string"}
                                }
                            }
                        },
                        "401": {
                            "description": "Authentication failed",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Identity is not an admin of every repository",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/whoami": {
                "get": {
                    "operationId": "whoami",
                    "summary": "Resolve the caller identity and authority",
                    "responses": {
                        "200": {
                            "description": "Authenticated peer context",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/WhoAmIResponse"}
                                }
                            }
                        },
                        "401": {
                            "description": "Authentication failed",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Identity has no forge authority",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/openapi.json": {
                "get": {
                    "operationId": "openapi",
                    "summary": "Fetch this OpenAPI document",
                    "responses": {
                        "200": {
                            "description": "OpenAPI 3.1.0 document",
                            "content": {
                                "application/json": {
                                    "schema": {"type": "object"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/github/app": {
                "get": {
                    "operationId": "getGitHubApp",
                    "summary": "Read server-wide GitHub App connection status",
                    "responses": {
                        "200": {
                            "description": "GitHub App status",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/GitHubAppStatusResponse"}
                                }
                            }
                        },
                        "401": {
                            "description": "Authentication failed",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                },
                "delete": {
                    "operationId": "disconnectGitHubApp",
                    "summary": "Disconnect a manifest-configured GitHub App",
                    "responses": {
                        "204": {"description": "GitHub App disconnected"},
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "404": {
                            "description": "GitHub App is not configured",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "409": {
                            "description": "GitHub App is managed by environment variables",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/github/setup": {
                "get": {
                    "operationId": "githubAppSetup",
                    "summary": "Render the auto-submitting GitHub App manifest registration form",
                    "parameters": [
                        {
                            "name": "org",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "name",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "HTML manifest form page",
                            "content": {
                                "text/html": {
                                    "schema": {"type": "string"}
                                }
                            }
                        },
                        "400": {
                            "description": "Invalid organization name",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "409": {
                            "description": "GitHub App is managed by environment variables",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/github/callback": {
                "get": {
                    "operationId": "githubAppCallback",
                    "summary": "Complete GitHub App manifest registration callback",
                    "parameters": [
                        {
                            "name": "code",
                            "in": "query",
                            "required": true,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "state",
                            "in": "query",
                            "required": true,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "Connected confirmation page when no install URL is available",
                            "content": {
                                "text/html": {
                                    "schema": {"type": "string"}
                                }
                            }
                        },
                        "303": {
                            "description": "Redirect to GitHub App installation page"
                        },
                        "400": {
                            "description": "Missing code or invalid/expired/reused state",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "409": {
                            "description": "GitHub App is managed by environment variables",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "502": {
                            "description": "GitHub API conversion failed",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/github/installed": {
                "get": {
                    "operationId": "githubAppInstalled",
                    "summary": "Verify and record the default GitHub App installation ID",
                    "parameters": [
                        {
                            "name": "installation_id",
                            "in": "query",
                            "required": true,
                            "schema": {"type": "integer", "minimum": 1}
                        },
                        {
                            "name": "setup_action",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "HTML confirmation page",
                            "content": {
                                "text/html": {
                                    "schema": {"type": "string"}
                                }
                            }
                        },
                        "400": {
                            "description": "Missing or invalid installation_id or unconfigured App",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "502": {
                            "description": "GitHub API installation verification failed",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/repos": {
                "get": {
                    "operationId": "listRepos",
                    "summary": "List repositories visible to the caller",
                    "responses": {
                        "200": {
                            "description": "Visible repositories",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ListReposResponse"}
                                }
                            }
                        },
                        "403": {
                            "description": "Forbidden",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                },
                "post": {
                    "operationId": "createRepo",
                    "summary": "Create a repository",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/CreateRepoRequest"}
                            }
                        }
                    },
                    "responses": {
                        "201": {
                            "description": "Repository created",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/RepoSummary"}
                                }
                            }
                        },
                        "400": {
                            "description": "Invalid repository name",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "409": {
                            "description": "Repository already exists",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/repos/{name}": {
                "parameters": [
                    {
                        "name": "name",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "delete": {
                    "operationId": "deleteRepo",
                    "summary": "Delete a repository",
                    "parameters": [
                        {
                            "name": "purge",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "boolean", "default": false},
                            "description": "When true, delete all bucket objects under repos/{name}/."
                        }
                    ],
                    "responses": {
                        "204": {"description": "Repository deleted"},
                        "400": {
                            "description": "Invalid repository name",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "404": {
                            "description": "Repository not found",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/repos/{name}/import-local": {
                "parameters": [
                    {
                        "name": "name",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "importLocalRepo",
                    "summary": "Import a local Git repository",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/ImportLocalGitRequest"}
                            }
                        }
                    },
                    "responses": {
                        "201": {
                            "description": "Repository imported",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ImportLocalGitResponse"}
                                }
                            }
                        },
                        "400": {
                            "description": "Invalid request",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "409": {
                            "description": "Repository already exists",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/repos/{name}/import-bundle": {
                "parameters": [
                    {
                        "name": "name",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    },
                    {
                        "name": "branch",
                        "in": "query",
                        "required": false,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "importBundleRepo",
                    "summary": "Import an uploaded Git bundle as a new repository",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/octet-stream": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "201": {
                            "description": "Repository imported",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ImportLocalGitResponse"}
                                }
                            }
                        },
                        "400": {
                            "description": "Invalid bundle or repository name",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "409": {
                            "description": "Repository already exists",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/repos/{name}/import-github": {
                "parameters": [
                    {
                        "name": "name",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "importGitHubRepo",
                    "summary": "Import a repository from GitHub using the configured GitHub App",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/ImportGitHubRequest"}
                            }
                        }
                    },
                    "responses": {
                        "201": {
                            "description": "Repository imported",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ImportGitHubResponse"}
                                }
                            }
                        },
                        "400": {
                            "description": "Invalid request or GitHub App is not configured",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "409": {
                            "description": "Repository already exists",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "502": {
                            "description": "GitHub API or git clone failed",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/export/git-bundle": {
                "get": {
                    "operationId": "exportGitBundle",
                    "summary": "Export repository bookmarks or a revision as a Git bundle",
                    "parameters": [
                        {
                            "name": "rev",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "branch",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "Git bundle bytes",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        },
                        "400": {
                            "description": "Invalid revision or branch name",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "404": {
                            "description": "Revision not found",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/info": {
                "get": {
                    "operationId": "getInfo",
                    "summary": "Read repository protocol info",
                    "responses": {
                        "200": {
                            "description": "Repository info",
                            "content": {
                                "application/json": {
                                    "schema": {"type": "object"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/objects/{kind}/{id}": {
                "parameters": [
                    {
                        "name": "kind",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    },
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "get": {
                    "operationId": "getObject",
                    "summary": "Read an object by kind and ID",
                    "responses": {
                        "200": {
                            "description": "Object bytes",
                            "headers": {
                                "tandem-normalized-tree": {
                                    "description": "Present if the server checked the Git tree against the id, but jj's form of it, which is the body, hashes to another id",
                                    "schema": {"type": "string"}
                                }
                            },
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        },
                        "404": {
                            "description": "Object not found",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/objects/{kind}": {
                "parameters": [
                    {
                        "name": "kind",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "putObject",
                    "summary": "Store an object of a kind",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/octet-stream": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Stored object ID and normalized bytes",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/objects:batch": {
                "post": {
                    "operationId": "putObjectsBatch",
                    "summary": "Store a batch of objects",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/octet-stream": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Batch outcomes",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/objects:stream": {
                "post": {
                    "operationId": "streamObjects",
                    "summary": "Stream immutable objects by id",
                    "description": "Answers up to 4096 ids in request order. The response may end early; its end marker says how many ids were answered. A record can mark a tree as normalized: the server checked the Git tree against the id, but jj's form of it hashes to another id.",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/vnd.tandem.fetch": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Object stream",
                            "content": {
                                "application/vnd.tandem.fetch": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        },
                        "503": {
                            "description": "The host serves as many streams as it can",
                            "headers": {
                                "Retry-After": {
                                    "description": "Seconds to wait before the next attempt",
                                    "schema": {"type": "integer"}
                                }
                            },
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/ops:stream": {
                "post": {
                    "operationId": "streamHistory",
                    "summary": "Stream operations with their views and commits",
                    "description": "The request names wanted and held operations, up to 1024 together. The answer has the wanted ones and their ancestors, newest first, without the held ones and theirs. It may end early; its end marker then says that there is more.",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/vnd.tandem.fetch": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Operation stream",
                            "content": {
                                "application/vnd.tandem.fetch": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        },
                        "503": {
                            "description": "The host serves as many streams as it can",
                            "headers": {
                                "Retry-After": {
                                    "description": "Seconds to wait before the next attempt",
                                    "schema": {"type": "integer"}
                                }
                            },
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/objects:fetch": {
                "post": {
                    "operationId": "fetchObjectsV05",
                    "deprecated": true,
                    "summary": "Batch read for v0.5.0 clients",
                    "responses": {"200": {"description": "Object frames"}}
                }
            },
            "/api/trees:prefetch": {
                "post": {
                    "operationId": "prefetchTreeV05",
                    "deprecated": true,
                    "summary": "Tree prefetch for v0.5.0 clients",
                    "responses": {"200": {"description": "Object frames"}}
                }
            },
            "/api/log": {
                "get": {
                    "operationId": "getLog",
                    "summary": "List commits",
                    "parameters": [
                        {
                            "name": "revset",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "limit",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "integer", "minimum": 0}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "Commit log",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/LogResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/diff": {
                "get": {
                    "operationId": "getDiff",
                    "summary": "Diff two revisions",
                    "parameters": [
                        {
                            "name": "rev",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "to",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "from",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "path",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "Diff",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/DiffResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/tree": {
                "get": {
                    "operationId": "getTree",
                    "summary": "List tree entries for a revision",
                    "parameters": [
                        {
                            "name": "rev",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "path",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "sparse",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "Tree listing",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/TreeListResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/files/{path}": {
                "parameters": [
                    {
                        "name": "path",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "get": {
                    "operationId": "getFile",
                    "summary": "Read a file at a revision",
                    "parameters": [
                        {
                            "name": "rev",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "File bytes",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/search": {
                "get": {
                    "operationId": "getSearch",
                    "summary": "Search file contents",
                    "parameters": [
                        {
                            "name": "q",
                            "in": "query",
                            "required": true,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "rev",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "path",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "regex",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "boolean"}
                        },
                        {
                            "name": "limit",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "integer", "minimum": 0}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "Search matches",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/SearchResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/workspaces": {
                "get": {
                    "operationId": "listWorkspaces",
                    "summary": "List workspaces",
                    "responses": {
                        "200": {
                            "description": "Workspaces",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ListWorkspacesResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/workspaces/{id}": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "get": {
                    "operationId": "getWorkspace",
                    "summary": "Read one workspace",
                    "responses": {
                        "200": {
                            "description": "Workspace summary",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/WorkspaceSummary"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/workspaces/{id}/snapshot": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "snapshotWorkspace",
                    "summary": "Snapshot files into a workspace",
                    "description": "Amends the commit of the workspace. If that commit is published (it landed, or somebody published it or a commit on top of it), the snapshot becomes a new change on top of it, with a new change ID and the description of the request. A snapshot that changes nothing then keeps the commit.",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/SnapshotRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Snapshot result",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/SnapshotResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/workspaces/{id}/new": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "newWorkspaceCommit",
                    "summary": "Create a new commit in a workspace",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/NewCommitRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "New commit result",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/SnapshotResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/workspaces/{id}/describe": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "describeWorkspace",
                    "summary": "Rewrite the description of a workspace commit",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/DescribeRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Describe result",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/SnapshotResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/workspaces/{id}/squash": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "squashWorkspace",
                    "summary": "Squash a workspace commit",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/SquashRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Squash result",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/SnapshotResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/workspaces/{id}/rebase": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "rebaseWorkspace",
                    "summary": "Rebase a workspace onto a destination",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/RebaseRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Rebase result",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/SnapshotResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/workspaces/{id}/writer": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "claimWriterRole",
                    "summary": "Claim or renew the workspace writer role",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["holder"],
                                    "properties": {
                                        "holder": {"type": "string"},
                                        "ttlSeconds": {"type": "integer", "minimum": 0}
                                    }
                                }
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Writer role claimed",
                            "content": {
                                "application/json": {
                                    "schema": {"type": "object"}
                                }
                            }
                        },
                        "403": {
                            "description": "Workspace scope denied",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "409": {
                            "description": "Another writer currently holds the role",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/bookmarks": {
                "get": {
                    "operationId": "listBookmarks",
                    "summary": "List bookmarks",
                    "responses": {
                        "200": {
                            "description": "Bookmarks",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ListBookmarksResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/bookmarks/{name}": {
                "parameters": [
                    {
                        "name": "name",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "post": {
                    "operationId": "setBookmark",
                    "summary": "Create or move a bookmark",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/SetBookmarkRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {"description": "Bookmark updated"}
                    }
                },
                "delete": {
                    "operationId": "deleteBookmark",
                    "summary": "Delete a bookmark",
                    "responses": {
                        "200": {"description": "Bookmark deleted"}
                    }
                }
            },
            "/api/land": {
                "post": {
                    "operationId": "landChange",
                    "summary": "Land a revision, with every commit the bookmark lacks, onto a bookmark",
                    "description": "Rebases each commit and keeps change IDs, authors and descriptions. A commit that landed before is left out, also when it was reverted since, and so is one that has nothing left to add. Every other commit is rebased whole, as jj rebase does it. Landing a revision the bookmark already contains succeeds and changes nothing. A conflicted bookmark is refused: set it to one commit first.",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/LandRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Land result",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/LandResponse"}
                                }
                            }
                        },
                        "409": {
                            "description": "Land conflict",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/LandConflictBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/checks": {
                "get": {
                    "operationId": "listChecks",
                    "summary": "List CI checks, optionally filtered by change, commit, or revision",
                    "parameters": [
                        {
                            "name": "change_id",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "commit_id",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        },
                        {
                            "name": "rev",
                            "in": "query",
                            "required": false,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "Stored checks",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ListChecksResponse"}
                                }
                            }
                        }
                    }
                },
                "post": {
                    "operationId": "reportCheck",
                    "summary": "Report or update a CI check",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/ReportCheckRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Recorded check",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/CheckRun"}
                                }
                            }
                        },
                        "403": {
                            "description": "Identity cannot report checks",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/storage": {
                "get": {
                    "operationId": "getStorageStats",
                    "summary": "Read repository storage statistics",
                    "responses": {
                        "200": {
                            "description": "Storage statistics",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/StorageStatsResponse"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/compact": {
                "post": {
                    "operationId": "compactRepository",
                    "summary": "Compact repository storage and optionally collect garbage",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/CompactRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Compaction result",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/CompactResponse"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/mirror/github": {
                "get": {
                    "operationId": "getGitHubMirror",
                    "summary": "Read GitHub push mirror configuration and sync status",
                    "responses": {
                        "200": {
                            "description": "GitHub mirror configuration and status",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/GitHubMirrorResponse"}
                                }
                            }
                        }
                    }
                },
                "put": {
                    "operationId": "setGitHubMirror",
                    "summary": "Configure the GitHub push mirror",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/SetGitHubMirrorRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Updated GitHub mirror configuration and status",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/GitHubMirrorResponse"}
                                }
                            }
                        },
                        "400": {
                            "description": "Invalid mirror configuration",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                },
                "delete": {
                    "operationId": "deleteGitHubMirror",
                    "summary": "Delete the GitHub push mirror configuration and status",
                    "responses": {
                        "204": {"description": "GitHub mirror deleted"},
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "404": {
                            "description": "GitHub mirror is not configured",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/mirror/github/sync": {
                "post": {
                    "operationId": "syncGitHubMirror",
                    "summary": "Trigger a GitHub push mirror sync",
                    "requestBody": {
                        "required": false,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/MirrorSyncRequest"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "GitHub mirror sync result",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/MirrorSyncResponse"}
                                }
                            }
                        },
                        "400": {
                            "description": "Mirror or GitHub App is not configured",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "403": {
                            "description": "Admin authority required",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        },
                        "502": {
                            "description": "GitHub API or git push failed",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/ErrorBody"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/events": {
                "get": {
                    "operationId": "events",
                    "summary": "Server-sent events for repository and check updates",
                    "responses": {
                        "200": {
                            "description": "Event stream",
                            "content": {
                                "text/event-stream": {
                                    "schema": {"type": "string"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/heads": {
                "get": {
                    "operationId": "getHeads",
                    "summary": "Read operation heads and their CAS version",
                    "responses": {
                        "200": {
                            "description": "Operation heads",
                            "content": {
                                "application/json": {
                                    "schema": {"type": "object"}
                                }
                            }
                        }
                    }
                },
                "post": {
                    "operationId": "updateHeads",
                    "summary": "Publish an operation and update heads",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"type": "object"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Heads updated",
                            "content": {
                                "application/json": {
                                    "schema": {"type": "object"}
                                }
                            }
                        },
                        "412": {
                            "description": "The repository never had this head version",
                            "content": {
                                "application/json": {
                                    "schema": {"type": "object"}
                                }
                            }
                        },
                        "503": {
                            "description": "Too many publishes wait, or the bucket does not answer; nothing is lost if the request is repeated after Retry-After"
                        }
                    }
                }
            },
            "/api/publish": {
                "post": {
                    "operationId": "publishPrepared",
                    "summary": "Publish a prepared operation and heads",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/octet-stream": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Prepared publish acknowledged",
                            "content": {
                                "application/json": {
                                    "schema": {"type": "object"}
                                }
                            }
                        },
                        "503": {
                            "description": "Too many publishes wait, or the bucket does not answer; nothing is lost if the request is repeated after Retry-After"
                        }
                    }
                }
            },
            "/api/ops": {
                "get": {
                    "operationId": "resolveOpPrefix",
                    "summary": "Resolve an operation ID prefix",
                    "parameters": [
                        {
                            "name": "prefix",
                            "in": "query",
                            "required": true,
                            "schema": {"type": "string"}
                        }
                    ],
                    "responses": {
                        "200": {
                            "description": "Prefix resolution",
                            "content": {
                                "application/json": {
                                    "schema": {"type": "object"}
                                }
                            }
                        }
                    }
                },
                "post": {
                    "operationId": "putOperation",
                    "summary": "Store an operation",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/octet-stream": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Stored operation ID",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/ops/{id}": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "get": {
                    "operationId": "getOperation",
                    "summary": "Read an operation",
                    "responses": {
                        "200": {
                            "description": "Operation bytes",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/ops:upload": {
                "post": {
                    "operationId": "putOperationWithView",
                    "summary": "Store an operation together with its view",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/octet-stream": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Stored operation and view IDs",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/views": {
                "post": {
                    "operationId": "putView",
                    "summary": "Store a view",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/octet-stream": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "responses": {
                        "200": {
                            "description": "Stored view ID",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        }
                    }
                }
            },
            "/api/views/{id}": {
                "parameters": [
                    {
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"}
                    }
                ],
                "get": {
                    "operationId": "getView",
                    "summary": "Read a view",
                    "responses": {
                        "200": {
                            "description": "View bytes",
                            "content": {
                                "application/octet-stream": {
                                    "schema": {"type": "string", "format": "binary"}
                                }
                            }
                        }
                    }
                }
            }
        },
        "components": {
            "schemas": {
                "ErrorBody": {
                    "type": "object",
                    "required": ["error"],
                    "properties": {
                        "error": {"type": "string"}
                    }
                },
                "Readiness": {
                    "type": "object",
                    "required": ["ready", "role", "reasons"],
                    "properties": {
                        "ready": {"type": "boolean"},
                        "role": {"type": "string", "enum": ["active", "standby", "fenced"]},
                        "reasons": {"type": "array", "items": {"type": "string"}}
                    }
                },
                "ForgeRole": {
                    "type": "string",
                    "enum": ["readonly", "workspace", "admin"]
                },
                "ForgeGrant": {
                    "type": "object",
                    "required": ["role"],
                    "properties": {
                        "role": {"$ref": "#/components/schemas/ForgeRole"},
                        "repos": {
                            "type": "array",
                            "items": {"type": "string"},
                            "default": ["*"]
                        },
                        "workspace": {"type": ["string", "null"]},
                        "statusWrite": {"type": "boolean", "default": false}
                    }
                },
                "WhoAmIResponse": {
                    "type": "object",
                    "required": [
                        "identity",
                        "nodeName",
                        "authMode",
                        "role",
                        "workspace",
                        "repos",
                        "grants",
                        "canWriteChecks"
                    ],
                    "properties": {
                        "identity": {"type": "string"},
                        "nodeName": {"type": ["string", "null"]},
                        "authMode": {"type": "string"},
                        "role": {"$ref": "#/components/schemas/ForgeRole"},
                        "workspace": {"type": ["string", "null"]},
                        "repos": {
                            "type": "array",
                            "items": {"type": "string"}
                        },
                        "grants": {
                            "type": "array",
                            "items": {"$ref": "#/components/schemas/ForgeGrant"}
                        },
                        "canWriteChecks": {"type": "boolean"}
                    }
                },
                "RepoSummary": {
                    "type": "object",
                    "required": ["name", "description", "createdAt"],
                    "properties": {
                        "name": {"type": "string"},
                        "description": {"type": ["string", "null"]},
                        "createdAt": {"type": "integer", "minimum": 0}
                    }
                },
                "ListReposResponse": {
                    "type": "object",
                    "required": ["repos"],
                    "properties": {
                        "repos": {
                            "type": "array",
                            "items": {"$ref": "#/components/schemas/RepoSummary"}
                        }
                    }
                },
                "CreateRepoRequest": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": {"type": "string"},
                        "description": {"type": ["string", "null"]}
                    }
                },
                "ImportLocalGitRequest": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string"},
                        "branch": {"type": ["string", "null"]}
                    }
                },
                "ImportLocalGitResponse": {
                    "type": "object",
                    "required": ["repo", "importedBookmarks", "headCommitId"],
                    "properties": {
                        "repo": {"$ref": "#/components/schemas/RepoSummary"},
                        "importedBookmarks": {
                            "type": "array",
                            "items": {"type": "string"}
                        },
                        "headCommitId": {"type": ["string", "null"]}
                    }
                },
                "LogResponse": {
                    "type": "object",
                    "required": ["commits"],
                    "properties": {
                        "commits": {
                            "type": "array",
                            "items": {"type": "object"}
                        }
                    }
                },
                "DiffResponse": {
                    "type": "object",
                    "required": ["fromCommitId", "toCommitId", "files"],
                    "properties": {
                        "fromCommitId": {"type": "string"},
                        "toCommitId": {"type": "string"},
                        "files": {
                            "type": "array",
                            "items": {"type": "object"}
                        }
                    }
                },
                "TreeListResponse": {
                    "type": "object",
                    "required": ["commitId", "changeId", "treeId", "entries"],
                    "properties": {
                        "commitId": {"type": "string"},
                        "changeId": {"type": "string"},
                        "treeId": {"type": "string"},
                        "entries": {
                            "type": "array",
                            "items": {"type": "object"}
                        }
                    }
                },
                "SearchResponse": {
                    "type": "object",
                    "required": ["commitId", "query", "matches", "truncated"],
                    "properties": {
                        "commitId": {"type": "string"},
                        "query": {"type": "string"},
                        "matches": {
                            "type": "array",
                            "items": {"type": "object"}
                        },
                        "truncated": {"type": "boolean"}
                    }
                },
                "WorkspaceSummary": {
                    "type": "object",
                    "required": [
                        "name",
                        "commitId",
                        "changeId",
                        "description",
                        "sparsePaths",
                        "hasConflict",
                        "sharded"
                    ],
                    "properties": {
                        "name": {"type": "string"},
                        "commitId": {"type": "string"},
                        "changeId": {"type": "string"},
                        "baseCommitId": {"type": ["string", "null"]},
                        "shardVersion": {"type": ["integer", "null"]},
                        "description": {"type": "string"},
                        "sparsePaths": {
                            "type": "array",
                            "items": {"type": "string"}
                        },
                        "hasConflict": {"type": "boolean"},
                        "sharded": {"type": "boolean"},
                        "updatedAt": {"type": ["integer", "null"]}
                    }
                },
                "ListWorkspacesResponse": {
                    "type": "object",
                    "required": ["workspaces"],
                    "properties": {
                        "workspaces": {
                            "type": "array",
                            "items": {"$ref": "#/components/schemas/WorkspaceSummary"}
                        }
                    }
                },
                "SnapshotRequest": {
                    "type": "object",
                    "properties": {
                        "expectedVersion": {"type": ["integer", "null"]},
                        "baseRev": {"type": ["string", "null"]},
                        "description": {"type": ["string", "null"]},
                        "sparsePaths": {
                            "type": ["array", "null"],
                            "items": {"type": "string"}
                        },
                        "changes": {
                            "type": "array",
                            "items": {"type": "object"}
                        }
                    }
                },
                "SnapshotResponse": {
                    "type": "object",
                    "required": [
                        "workspace",
                        "commitId",
                        "changeId",
                        "baseCommitId",
                        "shardVersion",
                        "hasConflict"
                    ],
                    "properties": {
                        "workspace": {"type": "string"},
                        "commitId": {"type": "string"},
                        "changeId": {"type": "string"},
                        "baseCommitId": {"type": "string"},
                        "shardVersion": {"type": "integer", "minimum": 0},
                        "hasConflict": {"type": "boolean"}
                    }
                },
                "NewCommitRequest": {
                    "type": "object",
                    "properties": {
                        "expectedVersion": {"type": ["integer", "null"]},
                        "parents": {
                            "type": ["array", "null"],
                            "items": {"type": "string"}
                        },
                        "description": {"type": ["string", "null"]}
                    }
                },
                "DescribeRequest": {
                    "type": "object",
                    "required": ["description"],
                    "properties": {
                        "expectedVersion": {"type": ["integer", "null"]},
                        "description": {"type": "string"}
                    }
                },
                "SquashRequest": {
                    "type": "object",
                    "properties": {
                        "expectedVersion": {"type": ["integer", "null"]},
                        "description": {"type": ["string", "null"]}
                    }
                },
                "RebaseRequest": {
                    "type": "object",
                    "required": ["destination"],
                    "properties": {
                        "expectedVersion": {"type": ["integer", "null"]},
                        "destination": {"type": "string"}
                    }
                },
                "SetBookmarkRequest": {
                    "type": "object",
                    "required": ["rev"],
                    "properties": {
                        "rev": {"type": "string"}
                    }
                },
                "LandRequest": {
                    "type": "object",
                    "required": ["source"],
                    "properties": {
                        "source": {"type": "string"},
                        "targetBookmark": {"type": ["string", "null"]},
                        "allowConflicts": {
                            "type": ["boolean", "null"],
                            "description": "Land even if the landed tip has conflicts. A conflict that a later commit of the stack resolves needs no permission."
                        },
                        "message": {
                            "type": ["string", "null"],
                            "description": "Description for the landed tip only."
                        }
                    }
                },
                "LandResponse": {
                    "type": "object",
                    "required": [
                        "landedCommitId",
                        "changeId",
                        "targetBookmark",
                        "headVersion",
                        "hasConflict",
                        "conflictedPaths"
                    ],
                    "properties": {
                        "landedCommitId": {"type": "string"},
                        "changeId": {"type": "string"},
                        "targetBookmark": {"type": "string"},
                        "previousCommitId": {"type": ["string", "null"]},
                        "headVersion": {"type": "integer", "minimum": 0},
                        "hasConflict": {"type": "boolean"},
                        "conflictedPaths": {
                            "type": "array",
                            "items": {"type": "string"}
                        }
                    }
                },
                "LandConflictBody": {
                    "type": "object",
                    "required": ["error", "conflictedPaths"],
                    "properties": {
                        "error": {"type": "string"},
                        "conflictedPaths": {
                            "type": "array",
                            "items": {"type": "string"}
                        }
                    }
                },
                "CheckStatus": {
                    "type": "string",
                    "enum": ["queued", "running", "passed", "failed", "cancelled"]
                },
                "CheckRun": {
                    "type": "object",
                    "required": [
                        "name",
                        "changeId",
                        "commitId",
                        "status",
                        "reporter",
                        "updatedAt"
                    ],
                    "properties": {
                        "name": {"type": "string"},
                        "changeId": {"type": "string"},
                        "commitId": {"type": "string"},
                        "status": {"$ref": "#/components/schemas/CheckStatus"},
                        "summary": {"type": ["string", "null"]},
                        "url": {"type": ["string", "null"]},
                        "reporter": {"type": "string"},
                        "updatedAt": {"type": "integer", "minimum": 0},
                        "durationMs": {"type": ["integer", "null"]}
                    }
                },
                "ReportCheckRequest": {
                    "type": "object",
                    "required": ["name", "changeId", "commitId", "status"],
                    "properties": {
                        "name": {"type": "string"},
                        "changeId": {"type": "string"},
                        "commitId": {"type": "string"},
                        "status": {"$ref": "#/components/schemas/CheckStatus"},
                        "summary": {"type": ["string", "null"]},
                        "url": {"type": ["string", "null"]},
                        "durationMs": {"type": ["integer", "null"]}
                    }
                },
                "ListChecksResponse": {
                    "type": "object",
                    "required": ["checks"],
                    "properties": {
                        "checks": {
                            "type": "array",
                            "items": {"$ref": "#/components/schemas/CheckRun"}
                        }
                    }
                },
                "StorageStatsResponse": {
                    "type": "object",
                    "required": [
                        "backend",
                        "location",
                        "checkpointLoaded",
                        "segmentCount",
                        "indexedObjects",
                        "replayedEntries",
                        "nvmeCacheUsedBytes",
                        "nvmeCacheMaxBytes",
                        "nvmeCacheEntries",
                        "nvmeCacheHits",
                        "nvmeCacheMisses",
                        "nvmeCacheEvictions"
                    ],
                    "properties": {
                        "backend": {"type": "string"},
                        "location": {"type": "string"},
                        "checkpointLoaded": {"type": "boolean"},
                        "checkpointId": {"type": ["string", "null"]},
                        "segmentCount": {"type": "integer", "minimum": 0},
                        "indexedObjects": {"type": "integer", "minimum": 0},
                        "replayedEntries": {"type": "integer", "minimum": 0},
                        "nvmeCacheUsedBytes": {"type": "integer", "minimum": 0},
                        "nvmeCacheMaxBytes": {"type": "integer", "minimum": 0},
                        "nvmeCacheEntries": {"type": "integer", "minimum": 0},
                        "nvmeCacheHits": {"type": "integer", "minimum": 0},
                        "nvmeCacheMisses": {"type": "integer", "minimum": 0},
                        "nvmeCacheEvictions": {"type": "integer", "minimum": 0}
                    }
                },
                "CompactRequest": {
                    "type": "object",
                    "properties": {
                        "gc": {"type": "boolean", "default": false}
                    }
                },
                "CompactResponse": {
                    "type": "object",
                    "required": [
                        "checkpointId",
                        "newSegmentIds",
                        "packedObjects",
                        "packedRawBytes",
                        "packedCompressedBytes",
                        "liveSegments",
                        "sweptWalEntries",
                        "sweptSegments",
                        "sweptCheckpoints"
                    ],
                    "properties": {
                        "checkpointId": {"type": "string"},
                        "newSegmentIds": {"type": "array", "items": {"type": "string"}},
                        "packedObjects": {"type": "integer", "minimum": 0},
                        "packedRawBytes": {"type": "integer", "minimum": 0},
                        "packedCompressedBytes": {"type": "integer", "minimum": 0},
                        "liveSegments": {"type": "integer", "minimum": 0},
                        "sweptWalEntries": {"type": "integer", "minimum": 0},
                        "sweptSegments": {"type": "integer", "minimum": 0},
                        "sweptCheckpoints": {"type": "integer", "minimum": 0}
                    }
                },
                "MirrorSyncState": {
                    "type": "string",
                    "enum": ["idle", "synced", "error"]
                },
                "GitHubMirrorConfig": {
                    "type": "object",
                    "required": [
                        "owner",
                        "repo",
                        "bookmarks",
                        "force",
                        "enabled",
                        "updatedAt"
                    ],
                    "properties": {
                        "owner": {"type": "string"},
                        "repo": {"type": "string"},
                        "installationId": {"type": ["integer", "null"], "minimum": 0},
                        "bookmarks": {
                            "type": "array",
                            "items": {"type": "string"}
                        },
                        "force": {"type": "boolean"},
                        "enabled": {"type": "boolean"},
                        "updatedAt": {"type": "integer", "minimum": 0}
                    }
                },
                "SetGitHubMirrorRequest": {
                    "type": "object",
                    "required": ["owner", "repo"],
                    "properties": {
                        "owner": {"type": "string"},
                        "repo": {"type": "string"},
                        "installationId": {"type": ["integer", "null"], "minimum": 0},
                        "bookmarks": {
                            "type": ["array", "null"],
                            "items": {"type": "string"}
                        },
                        "force": {"type": "boolean", "default": false},
                        "enabled": {"type": ["boolean", "null"]}
                    }
                },
                "MirrorSyncStatus": {
                    "type": "object",
                    "required": ["state", "pushedRefs"],
                    "properties": {
                        "state": {"$ref": "#/components/schemas/MirrorSyncState"},
                        "lastAttemptAt": {"type": ["integer", "null"], "minimum": 0},
                        "lastSuccessAt": {"type": ["integer", "null"], "minimum": 0},
                        "lastError": {"type": ["string", "null"]},
                        "pushedRefs": {
                            "type": "object",
                            "additionalProperties": {"type": "string"}
                        }
                    }
                },
                "GitHubMirrorResponse": {
                    "type": "object",
                    "required": ["appConfigured"],
                    "properties": {
                        "appConfigured": {"type": "boolean"},
                        "config": {
                            "oneOf": [
                                {"$ref": "#/components/schemas/GitHubMirrorConfig"},
                                {"type": "null"}
                            ]
                        },
                        "status": {
                            "oneOf": [
                                {"$ref": "#/components/schemas/MirrorSyncStatus"},
                                {"type": "null"}
                            ]
                        }
                    }
                },
                "MirrorSyncRequest": {
                    "type": "object",
                    "properties": {
                        "force": {"type": "boolean", "default": false}
                    }
                },
                "MirrorSyncResponse": {
                    "type": "object",
                    "required": ["pushedRefs", "skipped", "status"],
                    "properties": {
                        "pushedRefs": {
                            "type": "object",
                            "additionalProperties": {"type": "string"}
                        },
                        "skipped": {"type": "boolean"},
                        "status": {"$ref": "#/components/schemas/MirrorSyncStatus"}
                    }
                },
                "GitHubAppSource": {
                    "type": "string",
                    "enum": ["none", "env", "manifest"]
                },
                "GitHubAppStatusResponse": {
                    "type": "object",
                    "required": ["configured", "source"],
                    "properties": {
                        "configured": {"type": "boolean"},
                        "source": {"$ref": "#/components/schemas/GitHubAppSource"},
                        "appId": {"type": ["integer", "null"], "minimum": 1},
                        "slug": {"type": ["string", "null"]},
                        "name": {"type": ["string", "null"]},
                        "htmlUrl": {"type": ["string", "null"]},
                        "installUrl": {"type": ["string", "null"]},
                        "defaultInstallationId": {"type": ["integer", "null"], "minimum": 1},
                        "setupUrl": {"type": ["string", "null"]}
                    }
                },
                "ImportGitHubRequest": {
                    "type": "object",
                    "required": ["owner", "repo"],
                    "properties": {
                        "owner": {"type": "string"},
                        "repo": {"type": "string"},
                        "branch": {"type": ["string", "null"]},
                        "installationId": {"type": ["integer", "null"], "minimum": 1},
                        "mirror": {"type": "boolean", "default": false},
                        "bookmarks": {
                            "type": ["array", "null"],
                            "items": {"type": "string"}
                        },
                        "force": {"type": "boolean", "default": false}
                    }
                },
                "ImportGitHubResponse": {
                    "type": "object",
                    "required": ["repo", "importedBookmarks", "headCommitId"],
                    "properties": {
                        "repo": {"$ref": "#/components/schemas/RepoSummary"},
                        "importedBookmarks": {
                            "type": "array",
                            "items": {"type": "string"}
                        },
                        "headCommitId": {"type": ["string", "null"]},
                        "mirror": {
                            "oneOf": [
                                {"$ref": "#/components/schemas/GitHubMirrorConfig"},
                                {"type": "null"}
                            ]
                        }
                    }
                }
            }
        }
}"##;

/// Return the complete OpenAPI 3.1.0 description of the HTTP API.
pub fn openapi_document() -> Value {
    let mut document: Value =
        serde_json::from_str(OPENAPI_JSON).expect("embedded OpenAPI document is valid JSON");
    document["info"]["version"] = Value::String(env!("CARGO_PKG_VERSION").to_string());
    document
}
