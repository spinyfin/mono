import Boss

@main
private enum ComponentCaptureMain {
    @MainActor
    static func main() {
        BossComponentCaptureCLI.run()
    }
}
