// SPDX-License-Identifier: MPL-2.0
//
// Shared HTTP error-format helpers appended to action scripts by workflows.rs.
// GitHub REST errors use `message` plus `errors` entries with `field`/`code`;
// GitLab uses `message` (string or field map), `error_description` and `error`;
// Gitea uses `message` and `errors`.

function stove_provider_error_detail(string $provider, string $raw): string
{
    $decoded = json_decode($raw, true);
    if (!is_array($decoded)) {
        return '';
    }
    if (isset($decoded[0]) && is_array($decoded[0])) {
        $decoded = $decoded[0];
    }
    $parts = [];
    $keys = ['message', 'errors', 'error_description', 'error'];
    if (!in_array($provider, ['github', 'gitlab', 'gitea'], true)) {
        $keys[] = 'detail';
    }
    foreach ($keys as $key) {
        if (!array_key_exists($key, $decoded)) {
            continue;
        }
        if ($key === 'error' && array_key_exists('error_description', $decoded)) {
            continue;
        }
        stove_provider_error_flatten($parts, '', $decoded[$key]);
    }
    $joined = implode('; ', $parts);
    $cleaned = preg_replace('/[\x00-\x1F\x7F]+/', ' ', $joined);
    $collapsed = preg_replace('/\s+/', ' ', is_string($cleaned) ? $cleaned : $joined);
    $text = trim(is_string($collapsed) ? $collapsed : $joined);
    if ($text === '') {
        return '';
    }
    $matches = [];
    if (preg_match_all('/./us', $text, $matches) !== false && isset($matches[0]) && is_array($matches[0])) {
        $characters = $matches[0];
        if (count($characters) > 500) {
            return implode('', array_slice($characters, 0, 500)) . '...';
        }
        return $text;
    }
    if (strlen($text) > 500) {
        return substr($text, 0, 500) . '...';
    }
    return $text;
}

function stove_provider_error_flatten(array &$parts, string $label, mixed $value): void
{
    if (is_string($value)) {
        stove_provider_error_push($parts, $label, $value);
        return;
    }
    if (is_int($value) || is_float($value)) {
        stove_provider_error_push($parts, $label, (string) $value);
        return;
    }
    if (is_bool($value)) {
        stove_provider_error_push($parts, $label, $value ? 'true' : 'false');
        return;
    }
    if (!is_array($value)) {
        return;
    }
    if (isset($value['field']) && is_string($value['field'])) {
        $detail = $value['field'];
        if (isset($value['code']) && is_string($value['code'])) {
            $detail .= ': ' . $value['code'];
        }
        stove_provider_error_push($parts, $label, $detail);
        if (isset($value['message']) && is_string($value['message'])) {
            stove_provider_error_push($parts, $label, $value['message']);
        }
        return;
    }
    foreach ($value as $key => $item) {
        if (is_string($key) && in_array($key, ['resource', 'documentation_url', 'url', 'status', 'type'], true)) {
            continue;
        }
        $nextLabel = is_string($key) ? $key : $label;
        stove_provider_error_flatten($parts, $nextLabel, $item);
    }
}

function stove_provider_error_push(array &$parts, string $label, string $text): void
{
    $text = trim($text);
    if ($text === '') {
        return;
    }
    $entry = $label === '' ? $text : $label . ': ' . $text;
    if (!in_array($entry, $parts, true)) {
        $parts[] = $entry;
    }
}

function stove_http_error_message(string $provider, string $method, string $path, int $status, string $raw): string
{
    $detail = stove_provider_error_detail($provider, $raw);
    return $method . ' ' . $path . ' returned HTTP ' . $status . ($detail === '' ? '' : ': ' . $detail);
}
