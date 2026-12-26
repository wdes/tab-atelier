<?php
// SPDX-License-Identifier: MPL-2.0
//
// System workflow: apply a unified diff on a new branch and open a pull/merge
// request with a caller-supplied title and description.
//
// Inputs: diff, title, description, optional branch.
// Outputs: url, number, branch, files, skipped, provider.
// Supports GitHub, Gitea and GitLab repositories.

declare(strict_types=1);

function stove_http(string $method, string $url, array $headers, ?string $body): array
{
    [$status, $raw, $error] = stove_http_raw($method, $url, $headers, $body);
    $provider = (string) getenv('SOURCE_STOVE_AUDIT_PROVIDER');
    $detail = $status >= 400 ? stove_provider_error_detail($provider, $raw) : '';
    $auditFile = getenv('SOURCE_STOVE_AUDIT_FILE');
    if (is_string($auditFile) && $auditFile !== '') {
        $path = parse_url($url, PHP_URL_PATH);
        $entry = [
            'provider' => $provider,
            'method' => $method,
            'route' => $method . ' ' . (is_string($path) ? $path : $url),
            'status' => $status > 0 ? $status : null,
            'outcome' => ($error === '' && $status >= 200 && $status < 400) ? 'ok' : 'error',
            'error' => $error !== '' ? $error : ($detail === '' ? null : $status . ': ' . $detail),
        ];
        @file_put_contents(
            $auditFile,
            json_encode($entry, JSON_UNESCAPED_SLASHES) . "\n",
            FILE_APPEND
        );
    }
    return [$status, $raw, $error];
}

function stove_http_raw(string $method, string $url, array $headers, ?string $body): array
{
    if (function_exists('curl_init')) {
        $handle = curl_init($url);
        curl_setopt($handle, CURLOPT_RETURNTRANSFER, true);
        curl_setopt($handle, CURLOPT_CUSTOMREQUEST, $method);
        curl_setopt($handle, CURLOPT_HTTPHEADER, $headers);
        curl_setopt($handle, CURLOPT_TIMEOUT, 30);
        curl_setopt($handle, CURLOPT_CONNECTTIMEOUT, 10);
        curl_setopt($handle, CURLOPT_FOLLOWLOCATION, false);
        if ($body !== null) {
            curl_setopt($handle, CURLOPT_POSTFIELDS, $body);
        }
        $raw = curl_exec($handle);
        $status = (int) curl_getinfo($handle, CURLINFO_HTTP_CODE);
        $error = curl_error($handle);
        curl_close($handle);
        if ($raw === false) {
            return [0, '', $method . ' ' . $url . ' failed: ' . $error];
        }
        return [$status, (string) $raw, ''];
    }

    $context = stream_context_create([
        'http' => [
            'method' => $method,
            'header' => implode("\r\n", $headers),
            'content' => $body ?? '',
            'timeout' => 30,
            'ignore_errors' => true,
            'follow_location' => 0,
        ],
    ]);
    $raw = @file_get_contents($url, false, $context);
    $status = 0;
    if (isset($http_response_header) && is_array($http_response_header)) {
        foreach ($http_response_header as $line) {
            if (preg_match('#^HTTP/\S+\s+(\d{3})#', (string) $line, $matches) === 1) {
                $status = (int) $matches[1];
            }
        }
    }
    if ($raw === false) {
        return [$status, '', $method . ' ' . $url . ' failed (HTTP ' . $status . ')'];
    }
    return [$status, (string) $raw, ''];
}

function stove_seg_path(string $path): string
{
    return implode('/', array_map('rawurlencode', explode('/', $path)));
}

function stove_provider_headers(array $source): array
{
    $provider = (string) ($source['provider'] ?? '');
    $token = (string) ($source['token'] ?? '');
    $headers = ['Accept: application/json', 'User-Agent: source-stove'];
    if ($provider === 'github') {
        $headers[] = 'Accept: application/vnd.github+json';
        $headers[] = 'X-GitHub-Api-Version: 2022-11-28';
        if ($token !== '') {
            $headers[] = 'Authorization: Bearer ' . $token;
        }
    } elseif ($provider === 'gitlab') {
        if ($token !== '') {
            $headers[] = 'PRIVATE-TOKEN: ' . $token;
        }
    } elseif ($provider === 'gitea') {
        if ($token !== '') {
            $headers[] = 'Authorization: token ' . $token;
        }
    }
    return $headers;
}

function stove_request(
    string $apiBase,
    array $source,
    string $method,
    string $path,
    mixed $payload = null,
    bool $allow404 = false,
    array $allowStatuses = []
): ?array {
    $url = rtrim($apiBase, '/') . $path;
    $headers = stove_provider_headers($source);
    $body = null;
    if ($payload !== null) {
        $body = json_encode($payload, JSON_UNESCAPED_SLASHES);
        $headers[] = 'Content-Type: application/json';
    }
    [$status, $raw, $error] = stove_http($method, $url, $headers, $body);
    if ($error !== '') {
        throw new RuntimeException($error);
    }
    if ($status === 404 && $allow404) {
        return null;
    }
    if (in_array($status, $allowStatuses, true)) {
        return null;
    }
    if ($status < 200 || $status >= 300) {
        throw new RuntimeException(
            stove_http_error_message((string) ($source['provider'] ?? ''), $method, $path, $status, $raw)
        );
    }
    if ($status === 204 || trim($raw) === '') {
        return null;
    }
    $decoded = json_decode($raw, true);
    if (!is_array($decoded)) {
        throw new RuntimeException($method . ' ' . $path . ' returned invalid JSON');
    }
    return $decoded;
}

function stove_write_outputs(string $path, array $outputs): void
{
    if ($path === '') {
        return;
    }
    $encoded = json_encode($outputs, JSON_UNESCAPED_SLASHES | JSON_PRETTY_PRINT);
    if ($encoded === false || file_put_contents($path, $encoded) === false) {
        throw new RuntimeException('could not write workflow outputs');
    }
}

function stove_apply_patch(string $original, array $hunks): string
{
    $trailing = true;
    if ($original === '') {
        $lines = [];
        $trailing = false;
    } else {
        if (substr($original, -1) !== "\n") {
            $trailing = false;
        } else {
            $original = substr($original, 0, -1);
        }
        $lines = explode("\n", $original);
    }
    $output = [];
    $cursor = 0;
    foreach ($hunks as $hunk) {
        if (!empty($hunk['new_no_newline'])) {
            $trailing = false;
        }
        $start = $hunk['old_start'] > 0 ? $hunk['old_start'] - 1 : 0;
        if ($start < $cursor) {
            throw new RuntimeException('overlapping diff hunks');
        }
        while ($cursor < $start && $cursor < count($lines)) {
            $output[] = $lines[$cursor];
            $cursor++;
        }
        foreach ($hunk['lines'] as $hunkLine) {
            $prefix = $hunkLine[0];
            $text = substr($hunkLine, 1);
            if ($prefix === ' ') {
                if ($cursor >= count($lines) || $lines[$cursor] !== $text) {
                    throw new RuntimeException('diff context mismatch at line ' . ($cursor + 1));
                }
                $output[] = $text;
                $cursor++;
            } elseif ($prefix === '-') {
                if ($cursor >= count($lines) || $lines[$cursor] !== $text) {
                    throw new RuntimeException('diff removal mismatch at line ' . ($cursor + 1));
                }
                $cursor++;
            } else {
                $output[] = $text;
            }
        }
    }
    while ($cursor < count($lines)) {
        $output[] = $lines[$cursor];
        $cursor++;
    }
    if ($output === []) {
        return '';
    }
    return implode("\n", $output) . ($trailing ? "\n" : '');
}

function stove_strip_diff_prefix(string $path): string
{
    $path = trim($path);
    $tab = strpos($path, "\t");
    if ($tab !== false) {
        $path = substr($path, 0, $tab);
    }
    if ($path === '/dev/null') {
        return $path;
    }
    if (str_starts_with($path, 'a/') || str_starts_with($path, 'b/')) {
        $path = substr($path, 2);
    }
    $path = ltrim($path, '/');
    if ($path === '' || str_contains($path, '..')) {
        throw new RuntimeException('invalid file path in diff: ' . $path);
    }
    return $path;
}

function stove_parse_diff(string $diff): array
{
    $lines = explode("\n", $diff);
    $patches = [];
    $current = null;
    $hunk = null;
    $lastPrefix = '';
    $count = count($lines);
    $finishHunk = static function () use (&$current, &$hunk): void {
        if ($current !== null && $hunk !== null) {
            $current['hunks'][] = $hunk;
            $hunk = null;
        }
    };
    $finishPatch = static function () use (&$patches, &$current): void {
        if ($current !== null) {
            $patches[] = $current;
            $current = null;
        }
    };
    for ($i = 0; $i < $count; $i++) {
        $rawLine = $lines[$i];
        if ($i === $count - 1 && ($rawLine === '' || $rawLine === "\r")) {
            continue;
        }
        if ($hunk !== null) {
            if (rtrim($rawLine, "\r") === '\\ No newline at end of file') {
                if ($lastPrefix === '+') {
                    $hunk['new_no_newline'] = true;
                }
                continue;
            }
            if ($rawLine === '' && ($hunk['old_remaining'] > 0 || $hunk['new_remaining'] > 0)) {
                $rawLine = ' ';
            }
            if ($rawLine !== '') {
                $prefix = $rawLine[0];
                if ($prefix === ' ' || $prefix === '+' || $prefix === '-') {
                    $hunk['lines'][] = $rawLine;
                    $lastPrefix = $prefix;
                    if ($prefix === ' ' && $hunk['old_remaining'] > 0 && $hunk['new_remaining'] > 0) {
                        $hunk['old_remaining']--;
                        $hunk['new_remaining']--;
                    } elseif ($prefix === '-' && $hunk['old_remaining'] > 0) {
                        $hunk['old_remaining']--;
                    } elseif ($prefix === '+' && $hunk['new_remaining'] > 0) {
                        $hunk['new_remaining']--;
                    }
                    if ($hunk['old_remaining'] === 0 && $hunk['new_remaining'] === 0) {
                        $finishHunk();
                    }
                    continue;
                }
            }
        }
        $line = rtrim($rawLine, "\r");
        if (str_starts_with($line, 'diff --git ')) {
            $finishHunk();
            $finishPatch();
            $current = ['old_path' => null, 'new_path' => null, 'hunks' => []];
            continue;
        }
        if (str_starts_with($line, '--- ')) {
            if ($current === null) {
                $current = ['old_path' => null, 'new_path' => null, 'hunks' => []];
            }
            $path = stove_strip_diff_prefix(substr($line, 4));
            $current['old_path'] = $path === '/dev/null' ? null : $path;
            continue;
        }
        if (str_starts_with($line, '+++ ')) {
            if ($current === null) {
                $current = ['old_path' => null, 'new_path' => null, 'hunks' => []];
            }
            $path = stove_strip_diff_prefix(substr($line, 4));
            $current['new_path'] = $path === '/dev/null' ? null : $path;
            continue;
        }
        if (str_starts_with($line, '@@ ')) {
            if ($current === null) {
                throw new RuntimeException('diff hunk before file header');
            }
            $finishHunk();
            if (preg_match('/^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/', $line, $matches) !== 1) {
                throw new RuntimeException('invalid diff hunk header: ' . $line);
            }
            $oldCount = isset($matches[2]) && $matches[2] !== '' ? (int) $matches[2] : 1;
            $newCount = isset($matches[4]) && $matches[4] !== '' ? (int) $matches[4] : 1;
            $hunk = [
                'old_start' => (int) $matches[1],
                'old_count' => $oldCount,
                'new_start' => (int) $matches[3],
                'new_count' => $newCount,
                'old_remaining' => $oldCount,
                'new_remaining' => $newCount,
                'lines' => [],
                'new_no_newline' => false,
            ];
            $lastPrefix = '';
            if ($oldCount === 0 && $newCount === 0) {
                $finishHunk();
            }
            continue;
        }
        if ($current !== null) {
            if (preg_match('/^(index |old mode |new mode |new file mode |deleted file mode |similarity index |rename from |rename to |Binary files )/', $line) === 1) {
                if (str_starts_with($line, 'Binary files ')) {
                    throw new RuntimeException('binary diffs are not supported');
                }
                continue;
            }
        }
        throw new RuntimeException('unexpected line in diff: ' . substr($line, 0, 120));
    }
    $finishHunk();
    $finishPatch();
    if ($patches === []) {
        throw new RuntimeException('diff contains no file patches');
    }
    foreach ($patches as &$patch) {
        if (($patch['old_path'] === null && $patch['new_path'] === null) || $patch['hunks'] === []) {
            throw new RuntimeException('diff contains an empty or unsupported patch');
        }
        foreach ($patch['hunks'] as &$hunk) {
            unset($hunk['old_remaining'], $hunk['new_remaining']);
        }
        unset($hunk);
    }
    unset($patch);
    return $patches;
}

function stove_fetch_json_file(
    string $apiBase,
    array $source,
    string $repoPath,
    string $filePath,
    string $ref
): array {
    $path = '/repos/' . stove_seg_path($repoPath) . '/contents/' . stove_seg_path($filePath);
    if ($ref !== '') {
        $path .= '?ref=' . rawurlencode($ref);
    }
    $data = stove_request($apiBase, $source, 'GET', $path, null, true);
    if ($data === null) {
        return [null, null];
    }
    if (!isset($data['content'], $data['sha'])) {
        throw new RuntimeException('provider returned no content/sha for ' . $filePath);
    }
    $content = base64_decode(str_replace(["\r", "\n"], '', (string) $data['content']), true);
    if ($content === false) {
        throw new RuntimeException('provider returned invalid base64 content for ' . $filePath);
    }
    return [$content, (string) $data['sha']];
}

function stove_fetch_gitlab_raw(
    string $apiBase,
    array $source,
    string $project,
    string $filePath,
    string $ref
): ?string {
    $url = rtrim($apiBase, '/') . '/projects/' . rawurlencode($project)
        . '/repository/files/' . rawurlencode($filePath) . '/raw';
    if ($ref !== '') {
        $url .= '?ref=' . rawurlencode($ref);
    }
    [$status, $raw, $error] = stove_http('GET', $url, stove_provider_headers($source), null);
    if ($error !== '') {
        throw new RuntimeException($error);
    }
    if ($status === 404) {
        return null;
    }
    if ($status < 200 || $status >= 300) {
        throw new RuntimeException(
            stove_http_error_message(
                'gitlab',
                'GET',
                (string) parse_url($url, PHP_URL_PATH),
                $status,
                $raw
            )
        );
    }
    return $raw;
}

function stove_default_branch(
    string $apiBase,
    array $source,
    string $provider,
    string $repoPath,
    string $externalId
): string {
    if ($provider === 'gitlab') {
        $data = stove_request($apiBase, $source, 'GET', '/projects/' . rawurlencode($externalId));
        return (string) ($data['default_branch'] ?? '');
    }
    $data = stove_request($apiBase, $source, 'GET', '/repos/' . stove_seg_path($repoPath));
    return (string) ($data['default_branch'] ?? '');
}

function stove_github_apply_patches(
    string $apiBase,
    array $source,
    string $writeRepoPath,
    string $readRepoPath,
    string $baseBranch,
    string $branch,
    array $patches,
    string $message
): void {
    $writeRepoApi = '/repos/' . stove_seg_path($writeRepoPath);
    foreach ($patches as $patch) {
        $filePath = $patch['new_path'] ?? $patch['old_path'];
        $contentsPath = $writeRepoApi . '/contents/' . stove_seg_path($filePath);
        if ($patch['new_path'] === null) {
            [, $sha] = stove_fetch_json_file($apiBase, $source, $readRepoPath, $filePath, $baseBranch);
            if ($sha === null) {
                throw new RuntimeException('file to delete not found: ' . $filePath);
            }
            stove_request($apiBase, $source, 'DELETE', $contentsPath, [
                'message' => $message,
                'sha' => $sha,
                'branch' => $branch,
            ]);
            continue;
        }
        if ($patch['old_path'] === null) {
            $newContent = stove_apply_patch('', $patch['hunks']);
            stove_request($apiBase, $source, 'PUT', $contentsPath, [
                'message' => $message,
                'content' => base64_encode($newContent),
                'branch' => $branch,
            ]);
            continue;
        }
        [$original, $sha] = stove_fetch_json_file($apiBase, $source, $readRepoPath, $filePath, $baseBranch);
        if ($original === null || $sha === null) {
            throw new RuntimeException('file to update not found: ' . $filePath);
        }
        $newContent = stove_apply_patch($original, $patch['hunks']);
        stove_request($apiBase, $source, 'PUT', $contentsPath, [
            'message' => $message,
            'content' => base64_encode($newContent),
            'sha' => $sha,
            'branch' => $branch,
        ]);
    }
}

function stove_github_pull_request(
    string $apiBase,
    array $source,
    string $repoPath,
    string $head,
    string $baseBranch,
    string $title,
    string $description
): array {
    $pull = stove_request($apiBase, $source, 'POST', '/repos/' . stove_seg_path($repoPath) . '/pulls', [
        'title' => $title,
        'body' => $description,
        'head' => $head,
        'base' => $baseBranch,
    ]);
    return [
        'url' => (string) ($pull['html_url'] ?? ''),
        'number' => isset($pull['number']) ? (int) $pull['number'] : null,
        'provider' => 'github',
    ];
}

function stove_open_github_fork(
    string $apiBase,
    array $source,
    string $repoPath,
    array $patches,
    string $branch,
    string $baseBranch,
    string $baseSha,
    string $title,
    string $description,
    string $message
): array {
    $user = stove_request($apiBase, $source, 'GET', '/user');
    $login = (string) ($user['login'] ?? '');
    if ($login === '') {
        throw new RuntimeException('could not determine the authenticated GitHub login for the fork fallback');
    }
    $repoName = basename($repoPath);
    $forkPath = $login . '/' . $repoName;
    $forkApi = '/repos/' . stove_seg_path($forkPath);
    $fork = stove_request($apiBase, $source, 'GET', $forkApi, null, true);
    if ($fork === null) {
        try {
            stove_request(
                $apiBase,
                $source,
                'POST',
                '/repos/' . stove_seg_path($repoPath) . '/forks',
                (object) []
            );
        } catch (RuntimeException $error) {
            if (str_contains($error->getMessage(), 'returned HTTP 403')) {
                throw new RuntimeException(
                    'GitHub refused both direct branch creation and fork creation for the token. '
                    . 'A fine-grained token needs Contents: Read and write on the repository for direct branches, '
                    . 'or Administration: Read and write (or Repository creation: write with Contents: read) for fork PRs. '
                    . 'A classic token with the repo scope also works. Original error: ' . $error->getMessage()
                );
            }
            throw $error;
        }
        for ($attempt = 0; $attempt < 20; $attempt++) {
            $fork = stove_request($apiBase, $source, 'GET', $forkApi, null, true);
            if ($fork !== null) {
                break;
            }
            usleep(500000);
        }
        if ($fork === null) {
            throw new RuntimeException('fork ' . $forkPath . ' did not become available');
        }
    }
    $forkRef = stove_request(
        $apiBase,
        $source,
        'GET',
        $forkApi . '/git/ref/heads/' . rawurlencode($baseBranch),
        null,
        true
    );
    $forkBaseSha = (string) ($forkRef['object']['sha'] ?? '');
    if ($forkBaseSha !== $baseSha) {
        stove_request(
            $apiBase,
            $source,
            'POST',
            $forkApi . '/merge-upstream',
            ['branch' => $baseBranch],
            false,
            [409, 422]
        );
        $forkRef = stove_request(
            $apiBase,
            $source,
            'GET',
            $forkApi . '/git/ref/heads/' . rawurlencode($baseBranch),
            null,
            true
        );
        $forkBaseSha = (string) ($forkRef['object']['sha'] ?? '');
        if ($forkBaseSha !== $baseSha) {
            throw new RuntimeException(
                'fork ' . $forkPath . ' could not be fast-forwarded to ' . $repoPath . '@' . $baseBranch
            );
        }
    }
    stove_request(
        $apiBase,
        $source,
        'POST',
        $forkApi . '/git/refs',
        ['ref' => 'refs/heads/' . $branch, 'sha' => $forkBaseSha],
        false,
        [422]
    );
    stove_github_apply_patches(
        $apiBase,
        $source,
        $forkPath,
        $repoPath,
        $baseBranch,
        $branch,
        $patches,
        $message
    );
    $result = stove_github_pull_request(
        $apiBase,
        $source,
        $repoPath,
        $login . ':' . $branch,
        $baseBranch,
        $title,
        $description
    );
    $result['branch'] = $branch;
    return $result;
}

function stove_open_github(
    string $apiBase,
    array $source,
    string $repoPath,
    array $patches,
    string $branch,
    string $baseBranch,
    string $title,
    string $description,
    string $message
): array {
    $repoApi = '/repos/' . stove_seg_path($repoPath);
    $reference = stove_request($apiBase, $source, 'GET', $repoApi . '/git/ref/heads/' . rawurlencode($baseBranch));
    $baseSha = (string) ($reference['object']['sha'] ?? '');
    if ($baseSha === '') {
        throw new RuntimeException('could not resolve base branch sha for ' . $baseBranch);
    }
    $created = stove_request(
        $apiBase,
        $source,
        'POST',
        $repoApi . '/git/refs',
        ['ref' => 'refs/heads/' . $branch, 'sha' => $baseSha],
        false,
        [403]
    );
    if ($created === null) {
        return stove_open_github_fork(
            $apiBase,
            $source,
            $repoPath,
            $patches,
            $branch,
            $baseBranch,
            $baseSha,
            $title,
            $description,
            $message
        );
    }
    stove_github_apply_patches(
        $apiBase,
        $source,
        $repoPath,
        $repoPath,
        $baseBranch,
        $branch,
        $patches,
        $message
    );
    $result = stove_github_pull_request(
        $apiBase,
        $source,
        $repoPath,
        $branch,
        $baseBranch,
        $title,
        $description
    );
    $result['branch'] = $branch;
    return $result;
}

function stove_open_gitea(
    string $apiBase,
    array $source,
    string $repoPath,
    array $patches,
    string $branch,
    string $baseBranch,
    string $title,
    string $description,
    string $message
): array {
    $repoApi = '/repos/' . stove_seg_path($repoPath);
    stove_request($apiBase, $source, 'POST', $repoApi . '/branches', [
        'new_branch_name' => $branch,
        'old_branch_name' => $baseBranch,
    ]);
    foreach ($patches as $patch) {
        $filePath = $patch['new_path'] ?? $patch['old_path'];
        $contentsPath = $repoApi . '/contents/' . stove_seg_path($filePath);
        if ($patch['new_path'] === null) {
            [$original, $sha] = stove_fetch_json_file($apiBase, $source, $repoPath, $filePath, $baseBranch);
            if ($sha === null) {
                throw new RuntimeException('file to delete not found: ' . $filePath);
            }
            stove_request($apiBase, $source, 'DELETE', $contentsPath, [
                'message' => $message,
                'sha' => $sha,
                'branch' => $branch,
            ]);
            continue;
        }
        if ($patch['old_path'] === null) {
            $newContent = stove_apply_patch('', $patch['hunks']);
            stove_request($apiBase, $source, 'PUT', $contentsPath, [
                'message' => $message,
                'content' => base64_encode($newContent),
                'branch' => $branch,
            ]);
            continue;
        }
        [$original, $sha] = stove_fetch_json_file($apiBase, $source, $repoPath, $filePath, $baseBranch);
        if ($original === null || $sha === null) {
            throw new RuntimeException('file to update not found: ' . $filePath);
        }
        $newContent = stove_apply_patch($original, $patch['hunks']);
        stove_request($apiBase, $source, 'PUT', $contentsPath, [
            'message' => $message,
            'content' => base64_encode($newContent),
            'sha' => $sha,
            'branch' => $branch,
        ]);
    }
    $pull = stove_request($apiBase, $source, 'POST', $repoApi . '/pulls', [
        'title' => $title,
        'body' => $description,
        'head' => $branch,
        'base' => $baseBranch,
    ]);
    return [
        'url' => (string) ($pull['html_url'] ?? ''),
        'number' => isset($pull['number']) ? (int) $pull['number'] : null,
        'branch' => $branch,
        'provider' => 'gitea',
    ];
}

function stove_open_gitlab(
    string $apiBase,
    array $source,
    string $project,
    array $patches,
    string $branch,
    string $baseBranch,
    string $title,
    string $description,
    string $message
): array {
    $projectApi = '/projects/' . rawurlencode($project);
    stove_request($apiBase, $source, 'POST', $projectApi . '/repository/branches', [
        'branch' => $branch,
        'ref' => $baseBranch,
    ]);
    $actions = [];
    foreach ($patches as $patch) {
        $filePath = $patch['new_path'] ?? $patch['old_path'];
        if ($patch['new_path'] === null) {
            $actions[] = ['action' => 'delete', 'file_path' => $filePath];
            continue;
        }
        if ($patch['old_path'] === null) {
            $actions[] = [
                'action' => 'create',
                'file_path' => $filePath,
                'content' => stove_apply_patch('', $patch['hunks']),
            ];
            continue;
        }
        $original = stove_fetch_gitlab_raw($apiBase, $source, $project, $filePath, $baseBranch);
        if ($original === null) {
            throw new RuntimeException('file to update not found: ' . $filePath);
        }
        $actions[] = [
            'action' => 'update',
            'file_path' => $filePath,
            'content' => stove_apply_patch($original, $patch['hunks']),
        ];
    }
    stove_request($apiBase, $source, 'POST', $projectApi . '/repository/commits', [
        'branch' => $branch,
        'commit_message' => $message,
        'actions' => $actions,
    ]);
    $merge = stove_request($apiBase, $source, 'POST', $projectApi . '/merge_requests', [
        'source_branch' => $branch,
        'target_branch' => $baseBranch,
        'title' => $title,
        'description' => $description,
    ]);
    return [
        'url' => (string) ($merge['web_url'] ?? ''),
        'number' => isset($merge['iid']) ? (int) $merge['iid'] : null,
        'branch' => $branch,
        'provider' => 'gitlab',
    ];
}

function stove_main(array $argv): int
{
    $contextPath = $argv[1] ?? getenv('SOURCE_STOVE_CONTEXT');
    $outputPath = $argv[2] ?? getenv('SOURCE_STOVE_OUTPUT_FILE');
    if (!is_string($outputPath)) {
        $outputPath = '';
    }
    if (!is_string($contextPath) || $contextPath === '' || !is_file($contextPath)) {
        throw new RuntimeException('missing workflow context file');
    }
    $context = json_decode((string) file_get_contents($contextPath), true);
    if (!is_array($context) || !isset($context['repository']) || !is_array($context['repository'])) {
        throw new RuntimeException('invalid workflow context JSON');
    }
    $repository = $context['repository'];
    if (!isset($repository['source']) || !is_array($repository['source'])) {
        throw new RuntimeException('workflow context is missing the source credential');
    }
    $source = $repository['source'];
    $provider = (string) ($repository['provider'] ?? '');
    $inputs = is_array($context['inputs'] ?? null) ? $context['inputs'] : [];
    $diff = (string) ($inputs['diff'] ?? '');
    $title = trim((string) ($inputs['title'] ?? ''));
    $description = (string) ($inputs['description'] ?? '');
    $branchInput = trim((string) ($inputs['branch'] ?? ''));
    if ($title === '') {
        throw new RuntimeException('input title is required');
    }
    if (trim($diff) === '') {
        echo "No changes to open a pull request for; skipped.\n";
        stove_write_outputs($outputPath, [
            'url' => null,
            'number' => null,
            'branch' => null,
            'files' => [],
            'skipped' => true,
            'provider' => $provider,
        ]);
        return 0;
    }
    $patches = stove_parse_diff($diff);
    $files = [];
    foreach ($patches as $patch) {
        $files[] = $patch['new_path'] ?? $patch['old_path'];
    }
    $apiBase = rtrim((string) ($source['api_base_url'] ?? ''), '/');
    $repoPath = (string) ($repository['path'] ?? '');
    $externalId = (string) ($repository['external_id'] ?? '');
    $baseBranch = trim((string) ($repository['default_branch'] ?? ''));
    if ($apiBase === '' || $repoPath === '') {
        throw new RuntimeException('workflow context is missing the API base or repository path');
    }
    if ($baseBranch === '') {
        $baseBranch = stove_default_branch($apiBase, $source, $provider, $repoPath, $externalId);
    }
    if ($baseBranch === '') {
        throw new RuntimeException('could not determine the default branch');
    }
    $branch = $branchInput !== ''
        ? $branchInput
        : 'source-stove/update-actions-' . gmdate('Ymd-His') . '-' . substr(sha1($diff), 0, 8);
    $message = $title;
    if ($provider === 'github') {
        $result = stove_open_github($apiBase, $source, $repoPath, $patches, $branch, $baseBranch, $title, $description, $message);
    } elseif ($provider === 'gitea') {
        $result = stove_open_gitea($apiBase, $source, $repoPath, $patches, $branch, $baseBranch, $title, $description, $message);
    } elseif ($provider === 'gitlab') {
        $result = stove_open_gitlab($apiBase, $source, $externalId, $patches, $branch, $baseBranch, $title, $description, $message);
    } else {
        throw new RuntimeException('unsupported provider for open-pr: ' . $provider);
    }
    $result['files'] = $files;
    $result['skipped'] = false;
    stove_write_outputs($outputPath, $result);
    echo 'Opened ' . ($provider === 'gitlab' ? 'merge request' : 'pull request') . ' '
        . (string) ($result['url'] ?? '') . ' on branch ' . $branch . ' (' . count($files)
        . " file(s)).\n";
    return 0;
}

try {
    exit(stove_main($argv));
} catch (Throwable $error) {
    echo 'ERROR: ' . $error->getMessage() . "\n";
    exit(1);
}
