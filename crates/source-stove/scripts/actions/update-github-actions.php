<?php
// SPDX-License-Identifier: MPL-2.0
//
// System action: update every `uses: owner/repo@ref` reference in
// .github/workflows/*.yml|yaml to the action repository's latest release.
//
// Contract: argv[1] (or SOURCE_STOVE_CONTEXT) is a JSON file describing the
// action, run, repository and source credential. The script commits each
// changed workflow through the GitHub Contents API.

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

function stove_api(
    string $apiBase,
    string $token,
    string $method,
    string $path,
    ?array $payload = null,
    bool $allow404 = false
): ?array {
    $url = rtrim($apiBase, '/') . $path;
    $headers = [
        'Accept: application/vnd.github+json',
        'User-Agent: source-stove',
        'X-GitHub-Api-Version: 2022-11-28',
    ];
    if ($token !== '') {
        $headers[] = 'Authorization: Bearer ' . $token;
    }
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
    if ($status < 200 || $status >= 300) {
        throw new RuntimeException(stove_http_error_message('github', $method, $path, $status, $raw));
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

function stove_seg_path(string $path): string
{
    return implode('/', array_map('rawurlencode', explode('/', $path)));
}

function stove_branch_query(string $branch): string
{
    return $branch === '' ? '' : '?ref=' . rawurlencode($branch);
}

function stove_lookup_latest(string $ownerRepo, string $apiBase, string $token): ?array
{
    $repoPath = '/repos/' . stove_seg_path($ownerRepo);
    $release = stove_api($apiBase, $token, 'GET', $repoPath . '/releases/latest', null, true);
    if (is_array($release) && isset($release['tag_name']) && is_string($release['tag_name']) && $release['tag_name'] !== '') {
        return [
            'tag' => $release['tag_name'],
            'api_base' => $apiBase,
            'token' => $token,
            'owner_repo' => $ownerRepo,
        ];
    }
    $tags = stove_api($apiBase, $token, 'GET', $repoPath . '/tags?per_page=10', null, true);
    if (is_array($tags) && isset($tags[0]['name']) && is_string($tags[0]['name']) && $tags[0]['name'] !== '') {
        return [
            'tag' => $tags[0]['name'],
            'api_base' => $apiBase,
            'token' => $token,
            'owner_repo' => $ownerRepo,
        ];
    }
    return null;
}

function stove_lookup_action_info(string $ownerRepo, array $context, array &$cache): ?array
{
    if (array_key_exists($ownerRepo, $cache)) {
        return $cache[$ownerRepo];
    }
    $source = $context['repository']['source'];
    $apiBase = rtrim((string) ($source['api_base_url'] ?? ''), '/');
    $actionsBase = rtrim((string) ($source['actions_api_base_url'] ?? $apiBase), '/');
    $token = (string) ($source['token'] ?? '');
    $primaryToken = $actionsBase === $apiBase ? $token : '';
    $info = stove_lookup_latest($ownerRepo, $actionsBase, $primaryToken);
    if ($info === null && $actionsBase !== 'https://api.github.com') {
        $host = strtolower((string) (parse_url((string) ($source['base_url'] ?? ''), PHP_URL_HOST) ?: ''));
        $fallbackToken = ($host === 'github.com' || $host === 'www.github.com') ? $token : '';
        $info = stove_lookup_latest($ownerRepo, 'https://api.github.com', $fallbackToken);
    }
    $cache[$ownerRepo] = $info;
    return $info;
}

function stove_resolve_tag_commit(array $info, string $tag): ?string
{
    $repoPath = '/repos/' . stove_seg_path((string) $info['owner_repo']);
    $reference = stove_api(
        (string) $info['api_base'],
        (string) $info['token'],
        'GET',
        $repoPath . '/git/ref/tags/' . rawurlencode($tag),
        null,
        true
    );
    if (!is_array($reference) || !isset($reference['object']['sha'])) {
        return null;
    }
    $sha = (string) $reference['object']['sha'];
    $type = isset($reference['object']['type']) ? (string) $reference['object']['type'] : 'commit';
    if ($type === 'tag') {
        $tagObject = stove_api(
            (string) $info['api_base'],
            (string) $info['token'],
            'GET',
            $repoPath . '/git/tags/' . rawurlencode($sha),
            null,
            true
        );
        if (is_array($tagObject) && isset($tagObject['object']['sha'])) {
            return strtolower((string) $tagObject['object']['sha']);
        }
        return null;
    }
    return strtolower($sha);
}

function stove_updated_ref(string $currentRef, array $info): string
{
    if (preg_match('/^[0-9a-fA-F]{40}$/', $currentRef) === 1) {
        $sha = stove_resolve_tag_commit($info, (string) $info['tag']);
        return $sha ?? $currentRef;
    }
    if (preg_match('/^v?\d+$/', $currentRef) === 1
        && preg_match('/^(v?)(\d+)/', (string) $info['tag'], $matches) === 1
    ) {
        $prefix = substr($currentRef, 0, 1) === 'v' ? 'v' : '';
        return $prefix . $matches[2];
    }
    return (string) $info['tag'];
}

function stove_update_workflow(
    string $content,
    array $context,
    string $filePath,
    array &$cache
): array {
    $changes = [];
    $pattern = '/^(\s*(?:-\s*)?uses:\s*)(["\']?)([A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+(?:\/[^@\s"\']+)?)@([^\s"\']+)(["\']?)(.*)$/m';
    $updated = preg_replace_callback(
        $pattern,
        function (array $matches) use ($context, $filePath, &$cache, &$changes): string {
            $prefix = $matches[1];
            $quote = $matches[2];
            $actionPath = $matches[3];
            $ref = $matches[4];
            $quoteEnd = $matches[5];
            $suffix = $matches[6];
            if (substr($actionPath, 0, 1) === '.') {
                return $matches[0];
            }
            $parts = explode('/', $actionPath);
            if (count($parts) < 2
                || $parts[0] === ''
                || $parts[1] === ''
                || $parts[0] === '.'
                || $parts[0] === '..'
                || $parts[1] === '.'
                || $parts[1] === '..'
                || preg_match('/^[A-Za-z0-9_.-]+$/', $parts[0]) !== 1
                || preg_match('/^[A-Za-z0-9_.-]+$/', $parts[1]) !== 1
            ) {
                return $matches[0];
            }
            $ownerRepo = $parts[0] . '/' . $parts[1];
            $info = stove_lookup_action_info($ownerRepo, $context, $cache);
            if ($info === null) {
                echo 'warning: ' . $filePath . ': no release or tag found for ' . $ownerRepo
                    . '; skipped ' . $actionPath . '@' . $ref . "\n";
                return $matches[0];
            }
            $newRef = stove_updated_ref($ref, $info);
            if ($newRef === $ref) {
                return $matches[0];
            }
            $changes[] = $filePath . ': ' . $actionPath . '@' . $ref . ' -> ' . $newRef;
            return $prefix . $quote . $actionPath . '@' . $newRef . $quoteEnd . $suffix;
        },
        $content
    );
    if ($updated === null) {
        throw new RuntimeException('failed to parse workflow ' . $filePath);
    }
    return [$updated, $changes];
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

function stove_split_content_lines(string $content): array
{
    if ($content === '') {
        return [[], false];
    }
    $trailing = true;
    if (substr($content, -1) !== "\n") {
        $trailing = false;
    } else {
        $content = substr($content, 0, -1);
    }
    return [explode("\n", $content), $trailing];
}

function stove_myers_ops(array $old, array $new): array
{
    $n = count($old);
    $m = count($new);
    if ($n === 0 && $m === 0) {
        return [];
    }
    $max = $n + $m;
    $offset = $max;
    $v = array_fill(0, 2 * $max + 3, 0);
    $v[$offset + 1] = 0;
    $trace = [];
    for ($d = 0; $d <= $max; $d++) {
        $trace[] = $v;
        for ($k = -$d; $k <= $d; $k += 2) {
            $idx = $offset + $k;
            if ($k === -$d || ($k !== $d && $v[$idx - 1] < $v[$idx + 1])) {
                $x = $v[$idx + 1];
            } else {
                $x = $v[$idx - 1] + 1;
            }
            $y = $x - $k;
            while ($x < $n && $y < $m && $old[$x] === $new[$y]) {
                $x++;
                $y++;
            }
            $v[$idx] = $x;
            if ($x >= $n && $y >= $m) {
                $x = $n;
                $y = $m;
                $ops = [];
                for ($back = $d; $back > 0; $back--) {
                    $previous = $trace[$back];
                    $diff = $x - $y;
                    $diffIdx = $offset + $diff;
                    if ($diff === -$back || ($diff !== $back && $previous[$diffIdx - 1] < $previous[$diffIdx + 1])) {
                        $prevK = $diff + 1;
                    } else {
                        $prevK = $diff - 1;
                    }
                    $prevX = $previous[$offset + $prevK];
                    $prevY = $prevX - $prevK;
                    while ($x > $prevX && $y > $prevY) {
                        $x--;
                        $y--;
                        $ops[] = ['equal', $old[$x]];
                    }
                    if ($x === $prevX) {
                        $y--;
                        $ops[] = ['insert', $new[$y]];
                    } else {
                        $x--;
                        $ops[] = ['delete', $old[$x]];
                    }
                }
                while ($x > 0 && $y > 0) {
                    $x--;
                    $y--;
                    $ops[] = ['equal', $old[$x]];
                }
                return array_reverse($ops);
            }
        }
    }
    return [];
}

function stove_unified_diff(string $path, string $oldContent, string $newContent): string
{
    if ($oldContent === $newContent) {
        return '';
    }
    [$oldLines] = stove_split_content_lines($oldContent);
    [$newLines] = stove_split_content_lines($newContent);
    $ops = stove_myers_ops($oldLines, $newLines);
    $changeIndexes = [];
    foreach ($ops as $index => $op) {
        if ($op[0] !== 'equal') {
            $changeIndexes[] = $index;
        }
    }
    if ($changeIndexes === []) {
        return '';
    }
    $oldBefore = array_fill(0, count($ops) + 1, 0);
    $newBefore = array_fill(0, count($ops) + 1, 0);
    for ($i = 0; $i < count($ops); $i++) {
        $oldBefore[$i + 1] = $oldBefore[$i] + ($ops[$i][0] === 'insert' ? 0 : 1);
        $newBefore[$i + 1] = $newBefore[$i] + ($ops[$i][0] === 'delete' ? 0 : 1);
    }
    $hunks = [];
    $change = 0;
    while ($change < count($changeIndexes)) {
        $first = $changeIndexes[$change];
        $last = $first;
        while ($change + 1 < count($changeIndexes) && $changeIndexes[$change + 1] - $last <= 7) {
            $change++;
            $last = $changeIndexes[$change];
        }
        $start = max(0, $first - 3);
        $end = min(count($ops) - 1, $last + 3);
        $oldCount = 0;
        $newCount = 0;
        $body = '';
        for ($i = $start; $i <= $end; $i++) {
            [$kind, $line] = $ops[$i];
            if ($kind === 'equal') {
                $oldCount++;
                $newCount++;
                $body .= ' ' . $line . "\n";
            } elseif ($kind === 'delete') {
                $oldCount++;
                $body .= '-' . $line . "\n";
            } else {
                $newCount++;
                $body .= '+' . $line . "\n";
            }
        }
        $oldStart = $oldCount > 0 ? $oldBefore[$start] + 1 : $oldBefore[$start];
        $newStart = $newCount > 0 ? $newBefore[$start] + 1 : $newBefore[$start];
        $hunks[] = '@@ -' . $oldStart . ',' . $oldCount . ' +' . $newStart . ',' . $newCount . " @@\n" . $body;
        $change++;
    }
    return 'diff --git a/' . $path . ' b/' . $path . "\n"
        . '--- a/' . $path . "\n"
        . '+++ b/' . $path . "\n"
        . implode('', $hunks);
}

function stove_main(array $argv): int
{
    $contextPath = $argv[1] ?? getenv('SOURCE_STOVE_CONTEXT');
    $outputPath = $argv[2] ?? getenv('SOURCE_STOVE_OUTPUT_FILE');
    if (!is_string($outputPath)) {
        $outputPath = '';
    }
    if (!is_string($contextPath) || $contextPath === '' || !is_file($contextPath)) {
        throw new RuntimeException('missing action context file');
    }
    $context = json_decode((string) file_get_contents($contextPath), true);
    if (!is_array($context) || !isset($context['repository']) || !is_array($context['repository'])) {
        throw new RuntimeException('invalid action context JSON');
    }
    $repository = $context['repository'];
    if (($repository['provider'] ?? '') !== 'github') {
        throw new RuntimeException('update-gh-actions only supports GitHub repositories');
    }
    if (!isset($repository['source']) || !is_array($repository['source'])) {
        throw new RuntimeException('action context is missing the source credential');
    }
    $source = $repository['source'];
    $apiBase = rtrim((string) ($source['api_base_url'] ?? ''), '/');
    $token = (string) ($source['token'] ?? '');
    $repoFull = (string) ($repository['path'] ?? '');
    $branch = (string) ($repository['default_branch'] ?? '');
    if ($apiBase === '' || $repoFull === '') {
        throw new RuntimeException('action context is missing the API base or repository path');
    }

    $repoUrlPath = '/repos/' . stove_seg_path($repoFull);
    $directory = stove_api(
        $apiBase,
        $token,
        'GET',
        $repoUrlPath . '/contents/.github/workflows' . stove_branch_query($branch),
        null,
        true
    );
    if ($directory === null) {
        stove_write_outputs($outputPath, [
            'diff' => '',
            'files' => [],
            'changes' => [],
            'has_changes' => false,
        ]);
        echo "No .github/workflows directory found; nothing to update.\n";
        return 0;
    }
    $files = [];
    foreach ($directory as $item) {
        if (!is_array($item) || ($item['type'] ?? '') !== 'file') {
            continue;
        }
        $path = $item['path'] ?? '';
        if (is_string($path) && preg_match('/\.ya?ml$/i', $path) === 1) {
            $files[] = $path;
        }
    }
    sort($files);
    if ($files === []) {
        stove_write_outputs($outputPath, [
            'diff' => '',
            'files' => [],
            'changes' => [],
            'has_changes' => false,
        ]);
        echo "No workflow files found; nothing to update.\n";
        return 0;
    }

    $cache = [];
    $allChanges = [];
    $changedFiles = [];
    $diffParts = [];
    $updatedFiles = 0;
    foreach ($files as $filePath) {
        $fileUrlPath = $repoUrlPath . '/contents/' . stove_seg_path($filePath)
            . stove_branch_query($branch);
        $fileInfo = stove_api($apiBase, $token, 'GET', $fileUrlPath);
        if (!is_array($fileInfo) || !isset($fileInfo['content'], $fileInfo['sha'])) {
            echo 'warning: ' . $filePath . ": missing content or sha; skipped\n";
            continue;
        }
        $content = base64_decode(str_replace(["\r", "\n"], '', (string) $fileInfo['content']), true);
        if ($content === false) {
            echo 'warning: ' . $filePath . ": invalid base64 content; skipped\n";
            continue;
        }
        [$updatedContent, $changes] = stove_update_workflow($content, $context, $filePath, $cache);
        if ($changes === []) {
            continue;
        }
        $fileDiff = stove_unified_diff($filePath, $content, $updatedContent);
        if ($fileDiff !== '') {
            $diffParts[] = $fileDiff;
            $changedFiles[] = $filePath;
        }
        $updatedFiles++;
        foreach ($changes as $change) {
            $allChanges[] = $change;
            echo 'updated ' . $change . "\n";
        }
    }
    $outputs = [
        'diff' => implode('', $diffParts),
        'files' => $changedFiles,
        'changes' => $allChanges,
        'has_changes' => $changedFiles !== [],
    ];
    stove_write_outputs($outputPath, $outputs);
    if ($allChanges === []) {
        echo "All GitHub Actions references are already up to date.\n";
        return 0;
    }
    echo 'Updated ' . $updatedFiles . ' workflow file(s), ' . count($allChanges)
        . " action reference(s) in diff output.\n";
    return 0;
}

try {
    exit(stove_main($argv));
} catch (Throwable $error) {
    echo 'ERROR: ' . $error->getMessage() . "\n";
    exit(1);
}
