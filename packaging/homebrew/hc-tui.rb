# Homebrew formula, published in https://github.com/BTL00/homebrew-tap (Formula/hc-tui.rb): brew install btl00/tap/hc-tui
class HcTui < Formula
  desc "Terminal UI for herdr-core: many coding agents in one terminal"
  homepage "https://github.com/BTL00/hc-tui"
  version "1.0.6"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/BTL00/hc-tui/releases/download/v1.0.6/hc-tui-v1.0.6-aarch64-apple-darwin.tar.gz"
      sha256 "bf7c0ac5c7b54f35b8883b5c4a9e55cb11dcc8bb979979bd20ca85af3f2aac25"
    end
    on_intel do
      url "https://github.com/BTL00/hc-tui/releases/download/v1.0.6/hc-tui-v1.0.6-x86_64-apple-darwin.tar.gz"
      sha256 "dd113ee365ce8c6a693b3e45d6c3aef68dcb20f5bb726b68489daa2ab2a42739"
    end
  end
  on_linux do
    on_arm do
      url "https://github.com/BTL00/hc-tui/releases/download/v1.0.6/hc-tui-v1.0.6-aarch64-unknown-linux-musl.tar.gz"
      sha256 "5ae423f8e1b742c9f70c5973d27ea4228077d726893e9d407081e59dcde13b65"
    end
    on_intel do
      url "https://github.com/BTL00/hc-tui/releases/download/v1.0.6/hc-tui-v1.0.6-x86_64-unknown-linux-musl.tar.gz"
      sha256 "5388548165087decc4a032d598f24abe316160651f63b5ce0822b7e93988133b"
    end
  end

  def install
    bin.install "hc-tui"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/hc-tui --version")
  end
end
