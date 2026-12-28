class Speck < Formula
  desc "Container runtime for Apple Silicon with VPN-proof networking"
  homepage "https://github.com/wasilak/speck"
  url "https://github.com/wasilak/speck/releases/download/v1.6.0/spk-v1.6.0-aarch64-apple-darwin.tar.gz"
  sha256 "abcd0d1d227f8fea1d4f6474a3e09646b553e9fc198f6cc3f62cb42cad9623f3"
  license "AGPL-3.0-only"

  depends_on arch: :arm64
  depends_on :macos

  def install
    bin.install "spk"
    bin.install_symlink "spk" => "speck"
    generate_completions_from_executable(bin/"spk", "completion")
    # Older archives generate spk completions even when invoked as speck.
    generate_completions_from_executable(bin/"speck", "completion") if File.symlink?("speck")
  end

  def caveats
    <<~EOS
      Start Speck (selects the 'speck' docker context, like colima start):
        spk start

      Stop / restart / remove the VM:
        spk stop
        spk restart
        spk delete

      The binary is ad-hoc signed with the virtualization entitlement and
      not notarized.
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/spk --version")
    assert_match version.to_s, shell_output("#{bin}/speck --version")
  end
end
