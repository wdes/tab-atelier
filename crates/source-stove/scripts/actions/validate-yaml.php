<?php
// SPDX-License-Identifier: MPL-2.0
//
// System action: validate a repository YAML file (input `file_path`) or inline
// YAML text (input `yaml_text`). Exactly one input must be provided.

declare(strict_types=1);

class StoveYamlError extends Exception
{
    public int $yamlLine;

    public function __construct(int $line, string $message)
    {
        parent::__construct($message);
        $this->yamlLine = $line;
    }
}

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

function stove_safe_repo_path(string $path): string
{
    $path = str_replace('\\', '/', trim($path));
    if ($path === '' || str_starts_with($path, '/') || preg_match('/[\x00-\x1F\x7F]/', $path) === 1) {
        throw new RuntimeException('invalid repository path');
    }
    foreach (explode('/', $path) as $part) {
        if ($part === '' || $part === '.' || $part === '..') {
            throw new RuntimeException('invalid repository path');
        }
    }
    return $path;
}

function stove_fetch_repository_file(array $repository, string $filePath): string
{
    $filePath = stove_safe_repo_path($filePath);
    $source = $repository['source'];
    $provider = (string) ($repository['provider'] ?? '');
    $apiBase = rtrim((string) ($source['api_base_url'] ?? ''), '/');
    $branch = (string) ($repository['default_branch'] ?? '');
    $headers = stove_provider_headers($source);

    if ($provider === 'github' || $provider === 'gitea') {
        $url = $apiBase . '/repos/' . stove_seg_path((string) $repository['path'])
            . '/contents/' . stove_seg_path($filePath);
        if ($branch !== '') {
            $url .= '?ref=' . rawurlencode($branch);
        }
        [$status, $raw, $error] = stove_http('GET', $url, $headers, null);
        if ($error !== '') {
            throw new RuntimeException($error);
        }
        if ($status < 200 || $status >= 300) {
            throw new RuntimeException(stove_http_error_message($provider, 'GET', $filePath, $status, $raw));
        }
        $data = json_decode($raw, true);
        if (!is_array($data) || !isset($data['content']) || !is_string($data['content'])) {
            throw new RuntimeException('provider returned no file content for ' . $filePath);
        }
        $decoded = base64_decode(str_replace(["\r", "\n"], '', $data['content']), true);
        if ($decoded === false) {
            throw new RuntimeException('provider returned invalid base64 content for ' . $filePath);
        }
        return $decoded;
    }

    if ($provider === 'gitlab') {
        $encodedFile = rawurlencode($filePath);
        $url = $apiBase . '/projects/' . rawurlencode((string) $repository['external_id'])
            . '/repository/files/' . $encodedFile . '/raw';
        if ($branch !== '') {
            $url .= '?ref=' . rawurlencode($branch);
        }
        [$status, $raw, $error] = stove_http('GET', $url, $headers, null);
        if ($error !== '') {
            throw new RuntimeException($error);
        }
        if ($status < 200 || $status >= 300) {
            throw new RuntimeException(stove_http_error_message($provider, 'GET', $filePath, $status, $raw));
        }
        return $raw;
    }

    throw new RuntimeException('unsupported provider for file validation: ' . $provider);
}

function stove_yaml_strip_comment(string $text): string
{
    $length = strlen($text);
    $quote = '';
    $escaped = false;
    for ($i = 0; $i < $length; $i++) {
        $character = $text[$i];
        if ($quote === '"') {
            if ($escaped) {
                $escaped = false;
            } elseif ($character === '\\') {
                $escaped = true;
            } elseif ($character === '"') {
                $quote = '';
            }
            continue;
        }
        if ($quote === "'") {
            if ($character === "'") {
                if ($i + 1 < $length && $text[$i + 1] === "'") {
                    $i++;
                } else {
                    $quote = '';
                }
            }
            continue;
        }
        if ($character === '"' || $character === "'") {
            $quote = $character;
            continue;
        }
        if ($character === '#' && ($i === 0 || $text[$i - 1] === ' ' || $text[$i - 1] === "\t")) {
            return substr($text, 0, $i);
        }
    }
    return $text;
}

function stove_yaml_preprocess(string $text): array
{
    $text = str_replace(["\r\n", "\r"], "\n", $text);
    if (substr($text, 0, 3) === "\xEF\xBB\xBF") {
        $text = substr($text, 3);
    }
    $lines = [];
    foreach (explode("\n", $text) as $index => $rawLine) {
        $lineNumber = $index + 1;
        $length = strlen($rawLine);
        $indent = 0;
        $cursor = 0;
        while ($cursor < $length) {
            $character = $rawLine[$cursor];
            if ($character === ' ') {
                $indent++;
                $cursor++;
                continue;
            }
            if ($character === "\t") {
                throw new StoveYamlError($lineNumber, 'tab character is not allowed for indentation');
            }
            break;
        }
        $content = stove_yaml_strip_comment(substr($rawLine, $cursor));
        $content = rtrim($content);
        if ($content === '') {
            continue;
        }
        $lines[] = ['indent' => $indent, 'text' => $content, 'line' => $lineNumber];
    }
    return $lines;
}

function stove_yaml_is_document_marker(string $text): bool
{
    return $text === '---' || $text === '...';
}

function stove_yaml_is_sequence_line(string $text): bool
{
    return $text === '-' || substr($text, 0, 2) === '- ';
}

function stove_yaml_find_mapping_colon(string $text): ?int
{
    $length = strlen($text);
    $quote = '';
    $escaped = false;
    $depth = 0;
    for ($i = 0; $i < $length; $i++) {
        $character = $text[$i];
        if ($quote === '"') {
            if ($escaped) {
                $escaped = false;
            } elseif ($character === '\\') {
                $escaped = true;
            } elseif ($character === '"') {
                $quote = '';
            }
            continue;
        }
        if ($quote === "'") {
            if ($character === "'") {
                if ($i + 1 < $length && $text[$i + 1] === "'") {
                    $i++;
                } else {
                    $quote = '';
                }
            }
            continue;
        }
        if ($character === '"' || $character === "'") {
            $quote = $character;
            continue;
        }
        if ($character === '[' || $character === '{') {
            $depth++;
            continue;
        }
        if (($character === ']' || $character === '}') && $depth > 0) {
            $depth--;
            continue;
        }
        if ($character === ':' && $depth === 0) {
            $next = $i + 1 < $length ? $text[$i + 1] : ' ';
            if ($next === ' ' || $next === "\t") {
                return $i;
            }
        }
    }
    return null;
}

function stove_yaml_unquote_key(string $key): string
{
    $key = trim($key);
    $length = strlen($key);
    if ($length >= 2) {
        $first = $key[0];
        $last = $key[$length - 1];
        if (($first === '"' && $last === '"') || ($first === "'" && $last === "'")) {
            return substr($key, 1, $length - 2);
        }
    }
    return $key;
}

function stove_yaml_split_mapping(string $text, int $lineNumber): array
{
    $colon = stove_yaml_find_mapping_colon($text);
    if ($colon === null) {
        throw new StoveYamlError($lineNumber, 'expected a mapping key followed by ": "');
    }
    $key = trim(substr($text, 0, $colon));
    if ($key === '') {
        throw new StoveYamlError($lineNumber, 'mapping key is empty');
    }
    $value = trim(substr($text, $colon + 1));
    return [stove_yaml_unquote_key($key), $value];
}

function stove_yaml_looks_like_block_scalar(string $value): bool
{
    return preg_match('/^[|>](?:[+-]?[1-9]?|[1-9][+-])$/', $value) === 1;
}

function stove_yaml_validate_flow(string $text, int $lineNumber): void
{
    $length = strlen($text);
    $stack = [];
    $quote = '';
    $escaped = false;
    for ($i = 0; $i < $length; $i++) {
        $character = $text[$i];
        if ($quote === '"') {
            if ($escaped) {
                $escaped = false;
            } elseif ($character === '\\') {
                $escaped = true;
            } elseif ($character === '"') {
                $quote = '';
            }
            continue;
        }
        if ($quote === "'") {
            if ($character === "'") {
                if ($i + 1 < $length && $text[$i + 1] === "'") {
                    $i++;
                } else {
                    $quote = '';
                }
            }
            continue;
        }
        if ($character === '"' || $character === "'") {
            $quote = $character;
            continue;
        }
        if ($character === '[' || $character === '{') {
            $stack[] = $character;
            continue;
        }
        if ($character === ']' || $character === '}') {
            if ($stack === []) {
                throw new StoveYamlError($lineNumber, 'unexpected closing bracket');
            }
            $open = array_pop($stack);
            if (($character === ']' && $open !== '[') || ($character === '}' && $open !== '{')) {
                throw new StoveYamlError($lineNumber, 'mismatched closing bracket');
            }
        }
    }
    if ($quote !== '') {
        throw new StoveYamlError($lineNumber, 'unclosed quoted string');
    }
    if ($stack !== []) {
        throw new StoveYamlError($lineNumber, 'unclosed flow collection');
    }
}

function stove_yaml_validate_quoted(string $value, int $lineNumber): void
{
    $quote = $value[0];
    $length = strlen($value);
    $escaped = false;
    for ($i = 1; $i < $length; $i++) {
        $character = $value[$i];
        if ($quote === '"') {
            if ($escaped) {
                $escaped = false;
            } elseif ($character === '\\') {
                $escaped = true;
            } elseif ($character === '"') {
                $rest = trim(substr($value, $i + 1));
                if ($rest !== '') {
                    throw new StoveYamlError($lineNumber, 'unexpected text after quoted string');
                }
                return;
            }
        } elseif ($character === "'") {
            if ($i + 1 < $length && $value[$i + 1] === "'") {
                $i++;
            } else {
                $rest = trim(substr($value, $i + 1));
                if ($rest !== '') {
                    throw new StoveYamlError($lineNumber, 'unexpected text after quoted string');
                }
                return;
            }
        }
    }
    throw new StoveYamlError($lineNumber, 'unclosed quoted string');
}

function stove_yaml_has_plain_mapping_value(string $value): bool
{
    return stove_yaml_find_mapping_colon($value) !== null;
}

function stove_yaml_parse_value(
    string $value,
    int $lineNumber,
    array $lines,
    int &$index,
    int $parentIndent
): mixed {
    $value = trim($value);
    if ($value === '') {
        return null;
    }
    if (stove_yaml_looks_like_block_scalar($value)) {
        while ($index < count($lines) && $lines[$index]['indent'] > $parentIndent) {
            $index++;
        }
        return null;
    }
    $first = $value[0];
    if ($first === '[' || $first === '{') {
        $combined = $value;
        while (true) {
            try {
                stove_yaml_validate_flow($combined, $lineNumber);
                break;
            } catch (StoveYamlError $error) {
                if ($index < count($lines) && $lines[$index]['indent'] > $parentIndent) {
                    $combined .= ' ' . $lines[$index]['text'];
                    $index++;
                    continue;
                }
                throw $error;
            }
        }
        return null;
    }
    if ($first === '"' || $first === "'") {
        stove_yaml_validate_quoted($value, $lineNumber);
        return null;
    }
    if ($first === '&' || $first === '!') {
        $space = strpos($value, ' ');
        if ($space === false) {
            return null;
        }
        $rest = trim(substr($value, $space + 1));
        if ($rest === '') {
            return null;
        }
        return stove_yaml_parse_value($rest, $lineNumber, $lines, $index, $parentIndent);
    }
    if ($first === '*') {
        if (preg_match('/^\*[A-Za-z0-9_.-]+$/', $value) !== 1) {
            throw new StoveYamlError($lineNumber, 'invalid alias');
        }
        return null;
    }
    if ($first === '@' || $first === '`') {
        throw new StoveYamlError($lineNumber, 'reserved indicator cannot start a plain scalar');
    }
    if (stove_yaml_has_plain_mapping_value($value)) {
        throw new StoveYamlError($lineNumber, 'mapping value is not allowed inside a plain scalar');
    }
    return null;
}

function stove_yaml_is_anchor_or_tag_only(string $value): bool
{
    return preg_match('/^[&!]\S+$/', trim($value)) === 1;
}

function stove_yaml_parse_mapping_entries(
    array $lines,
    int &$index,
    int $indent,
    string $firstContent = '',
    int $firstLineNumber = 0
): array {
    $result = [];
    $keys = [];
    $useFirst = $firstContent !== '';
    while (true) {
        if ($useFirst) {
            $content = $firstContent;
            $lineNumber = $firstLineNumber;
            $useFirst = false;
        } else {
            if ($index >= count($lines)) {
                break;
            }
            $line = $lines[$index];
            if ($line['indent'] < $indent) {
                break;
            }
            if ($line['indent'] > $indent) {
                throw new StoveYamlError($line['line'], 'unexpected indentation');
            }
            if (stove_yaml_is_document_marker($line['text'])) {
                break;
            }
            if (stove_yaml_is_sequence_line($line['text'])) {
                throw new StoveYamlError($line['line'], 'expected a mapping entry, found a sequence item');
            }
            $content = $line['text'];
            $lineNumber = $line['line'];
            $index++;
        }
        [$key, $valueText] = stove_yaml_split_mapping($content, $lineNumber);
        if (isset($keys[$key])) {
            throw new StoveYamlError($lineNumber, 'duplicate mapping key "' . $key . '"');
        }
        $keys[$key] = true;
        if ($valueText === '' || stove_yaml_is_anchor_or_tag_only($valueText)) {
            if ($index < count($lines) && $lines[$index]['indent'] > $indent) {
                $result[$key] = stove_yaml_parse_block($lines, $index, $lines[$index]['indent']);
            } else {
                $result[$key] = null;
            }
        } else {
            $result[$key] = stove_yaml_parse_value($valueText, $lineNumber, $lines, $index, $indent);
        }
    }
    return $result;
}

function stove_yaml_parse_sequence(array $lines, int &$index, int $indent): array
{
    $result = [];
    while ($index < count($lines)) {
        $line = $lines[$index];
        if ($line['indent'] < $indent) {
            break;
        }
        if ($line['indent'] > $indent) {
            throw new StoveYamlError($line['line'], 'unexpected indentation');
        }
        if (stove_yaml_is_document_marker($line['text'])) {
            break;
        }
        if (!stove_yaml_is_sequence_line($line['text'])) {
            throw new StoveYamlError($line['line'], 'expected a sequence item starting with "-"');
        }
        $text = $line['text'];
        $lineNumber = $line['line'];
        $afterDash = substr($text, 1);
        $spaces = strlen($afterDash) - strlen(ltrim($afterDash, ' '));
        $keyIndent = $indent + 1 + $spaces;
        $content = ltrim($afterDash);
        $index++;
        if ($content === '') {
            if ($index < count($lines) && $lines[$index]['indent'] > $indent) {
                $result[] = stove_yaml_parse_block($lines, $index, $lines[$index]['indent']);
            } else {
                $result[] = null;
            }
            continue;
        }
        if (stove_yaml_is_sequence_line($content)) {
            throw new StoveYamlError($lineNumber, 'nested compact sequence is not supported');
        }
        if (stove_yaml_find_mapping_colon($content) !== null) {
            $result[] = stove_yaml_parse_mapping_entries($lines, $index, $keyIndent, $content, $lineNumber);
            continue;
        }
        $value = stove_yaml_parse_value($content, $lineNumber, $lines, $index, $indent);
        if ($value === null && $index < count($lines) && $lines[$index]['indent'] > $indent) {
            while ($index < count($lines) && $lines[$index]['indent'] > $indent) {
                $index++;
            }
        }
        $result[] = $value;
    }
    return $result;
}

function stove_yaml_parse_block(array $lines, int &$index, int $indent): mixed
{
    if ($index >= count($lines)) {
        return null;
    }
    if ($lines[$index]['indent'] !== $indent) {
        throw new StoveYamlError($lines[$index]['line'], 'unexpected indentation');
    }
    if (stove_yaml_is_sequence_line($lines[$index]['text'])) {
        return stove_yaml_parse_sequence($lines, $index, $indent);
    }
    return stove_yaml_parse_mapping_entries($lines, $index, $indent);
}

function stove_yaml_validate(string $text): int
{
    $lines = stove_yaml_preprocess($text);
    if ($lines === []) {
        throw new StoveYamlError(1, 'document is empty');
    }
    $index = 0;
    $documents = 0;
    while ($index < count($lines)) {
        if (stove_yaml_is_document_marker($lines[$index]['text'])) {
            if ($lines[$index]['indent'] !== 0) {
                throw new StoveYamlError($lines[$index]['line'], 'document marker must not be indented');
            }
            $index++;
            continue;
        }
        if ($lines[$index]['indent'] !== 0) {
            throw new StoveYamlError($lines[$index]['line'], 'unexpected indentation at top level');
        }
        if (!stove_yaml_is_sequence_line($lines[$index]['text'])
            && stove_yaml_find_mapping_colon($lines[$index]['text']) === null
        ) {
            $line = $lines[$index];
            $index++;
            stove_yaml_parse_value($line['text'], $line['line'], $lines, $index, 0);
            while ($index < count($lines) && $lines[$index]['indent'] > 0) {
                $index++;
            }
            $documents++;
            continue;
        }
        stove_yaml_parse_block($lines, $index, 0);
        $documents++;
    }
    if ($documents === 0) {
        throw new StoveYamlError(1, 'document contains no YAML content');
    }
    return count($lines);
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
    $inputs = is_array($context['inputs'] ?? null) ? $context['inputs'] : [];
    $filePath = trim((string) ($inputs['file_path'] ?? ''));
    $yamlText = (string) ($inputs['yaml_text'] ?? '');
    if ($filePath === '' && trim($yamlText) === '') {
        throw new RuntimeException('provide either file_path or yaml_text');
    }
    if ($filePath !== '' && trim($yamlText) !== '') {
        throw new RuntimeException('provide either file_path or yaml_text, not both');
    }
    $label = $filePath !== '' ? $filePath : 'inline YAML text';
    $GLOBALS['stove_yaml_label'] = $label;
    $GLOBALS['stove_output_path'] = $outputPath;
    $content = $filePath !== '' ? stove_fetch_repository_file($repository, $filePath) : $yamlText;
    $lines = stove_yaml_validate($content);
    stove_write_outputs($outputPath, [
        'valid' => true,
        'label' => $label,
        'lines' => $lines,
        'error' => null,
    ]);
    echo 'YAML is valid: ' . $label . ' (' . $lines . " content line(s))\n";
    return 0;
}

try {
    exit(stove_main($argv));
} catch (StoveYamlError $error) {
    $label = (string) ($GLOBALS['stove_yaml_label'] ?? 'YAML');
    $outputPath = (string) ($GLOBALS['stove_output_path'] ?? '');
    stove_write_outputs($outputPath, [
        'valid' => false,
        'label' => $label,
        'lines' => 0,
        'error' => $error->getMessage(),
    ]);
    echo "YAML is invalid at line " . $error->yamlLine . ': ' . $error->getMessage() . "\n";
    exit(1);
} catch (Throwable $error) {
    echo 'ERROR: ' . $error->getMessage() . "\n";
    exit(1);
}
