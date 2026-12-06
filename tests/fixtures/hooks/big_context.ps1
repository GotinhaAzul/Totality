$context = 'x' * 20000
@{ decision = 'allow'; context = $context } | ConvertTo-Json -Compress
