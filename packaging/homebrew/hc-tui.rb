# Homebrew formula, published in https://github.com/BTL00/homebrew-tap (Formula/hc-tui.rb): brew install btl00/tap/hc-tui
class HcTui < Formula
  desc "Terminal UI for herdr-core: many coding agents in one terminal"
  homepage "https://github.com/BTL00/hc-tui"
  version "1.0.5"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/BTL00/hc-tui/releases/download/v1.0.5/hc-tui-v1.0.5-aarch64-apple-darwin.tar.gz"
      sha256 "e14e054218979324675ca9d547a2a948ba199e77b62b3fae8c4b2cb29c47e294"
    end
    on_intel do
      url "https://github.com/BTL00/hc-tui/releases/download/v1.0.5/hc-tui-v1.0.5-x86_64-apple-darwin.tar.gz"
      sha256 "5f8019f877803e47e6def20b7f615a7be3124dbfba39bf2d937a38037c8370f8"
    end
  end
  on_linux do
    on_arm do
      url "https://github.com/BTL00/hc-tui/releases/download/v1.0.5/hc-tui-v1.0.5-aarch64-unknown-linux-musl.tar.gz"
      sha256 "ea6f4ac2bb4108c88da298aad1d5bc043366a86481659dbfd9ab96938d471ea7"
    end
    on_intel do
      url "https://github.com/BTL00/hc-tui/releases/download/v1.0.5/hc-tui-v1.0.5-x86_64-unknown-linux-musl.tar.gz"
      sha256 "7dc7746f3b3d77da71f4204d20f081576a53593fafdb5e19d7eb637d161dcf88"
    end
  end

  def install
    bin.install "hc-tui"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/hc-tui --version")
  end
end
