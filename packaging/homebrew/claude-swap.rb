# Homebrew formula template for claude-swap. The release workflow's `homebrew`
# job fills in @VERSION@ and the @SHA256_*@ checksums from the release's
# SHA256SUMS and pushes the result to the tap. Not usable as is.
class ClaudeSwap < Formula
  desc "Multi-account switcher for Claude Code"
  homepage "https://github.com/tyevco/claude-swap-rs"
  version "@VERSION@"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/tyevco/claude-swap-rs/releases/download/v@VERSION@/cswap-@VERSION@-aarch64-apple-darwin.tar.gz"
      sha256 "@SHA256_AARCH64_APPLE_DARWIN@"
    end
    on_intel do
      url "https://github.com/tyevco/claude-swap-rs/releases/download/v@VERSION@/cswap-@VERSION@-x86_64-apple-darwin.tar.gz"
      sha256 "@SHA256_X86_64_APPLE_DARWIN@"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/tyevco/claude-swap-rs/releases/download/v@VERSION@/cswap-@VERSION@-aarch64-unknown-linux-musl.tar.gz"
      sha256 "@SHA256_AARCH64_UNKNOWN_LINUX_MUSL@"
    end
    on_intel do
      url "https://github.com/tyevco/claude-swap-rs/releases/download/v@VERSION@/cswap-@VERSION@-x86_64-unknown-linux-musl.tar.gz"
      sha256 "@SHA256_X86_64_UNKNOWN_LINUX_MUSL@"
    end
  end

  def install
    bin.install "cswap", "claude-swap"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/cswap --version")
    assert_match version.to_s, shell_output("#{bin}/claude-swap --version")
  end
end
