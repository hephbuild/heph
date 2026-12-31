# Ops

## Tagging a release

Put an annotated tag on the current commit, so that `.github/workflows/version.sh`
finds it:

```bash
git tag -a v1.0.0 -m "v1.0.0"
git push origin v1.0.0
```
