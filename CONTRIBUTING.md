# Contribution guidelines to Snow

1. PRs must pass automated checks on CI/CD, which include linting
   (`cargo clippy`), code formatting checks (`cargo fmt --check`),
   unit tests (`cargo test`) and build tests on various platforms.
2. Code must build without warnings.
3. Commits should be logically grouped changes with at least a one-liner
   summary of the change.
4. PRs will be reviewed by a human maintainer before merging.
5. Contributors are welcome to use any tools of their choice, provided
   they produce a result that passes automated checks and review. This
   includes the use of LLMs.
6. Contributors are expected to understand the changes they propose and
   ensure, as much as possible, they are accurate to real hardware. The
   output of an LLM alone is not a reference. Proper references include
   datasheets, other hardware specifications and empirical tests on real
   hardware. Contributors are encouraged to include references in their
   changes.
7. The responsibility and credit for a change ultimately lies with the
   contributor. As such, do not include AI-tools as co-authors in your
   commits. Disclosure of use of AI-tools through other means is allowed,
   but not required.
8. If code from another project is reused, contributors must ensure the
   license of that project is adhered to and is compatible with the MIT
   license of Snow. Include attribution and a reference to the original
   code.
9. Do not include copyrighted proprietary material, such as ROM images
   or source code, from Apple or other companies in your contributions.
   Do not use or link to leaked or confidential material. Citing publicly
   released documentation is fine.
10. By contributing, you agree to license your work under the MIT license.
    Reused third-party code keeps its original license (see rule 8).
