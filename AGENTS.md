# Dependency management

- Use package manager dependencies and commit the corresponding lockfiles. For Rust libraries use Cargo registry packages or upstream Git dependencies.
- Never vendor third-party libraries or copy third-party repositories or their source trees into this repository, including under renamed directories. Submit missing library functionality upstream.
- Keep required license notices in LICENSES. Do not put library code or assets there.
