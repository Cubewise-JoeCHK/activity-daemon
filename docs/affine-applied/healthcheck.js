// Container health probe for the affine app (podman HealthCmd=node …).
// Kept as a file so the quadlet HealthCmd line needs no shell quoting; the
// config volume mounts it into the container at
// /root/.affine/config/healthcheck.js.
fetch('http://127.0.0.1:3010/')
  .then((response) => process.exit(response.ok ? 0 : 1))
  .catch(() => process.exit(1));
