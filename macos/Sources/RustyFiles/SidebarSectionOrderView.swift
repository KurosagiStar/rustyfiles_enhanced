import AppKit

/// The settings table moves whole sections, including ones currently hidden in the sidebar.
@MainActor
final class SidebarSectionOrderView: FlippedView, NSTableViewDataSource, NSTableViewDelegate {
    typealias Section = AppSettings.SidebarSection
    private static let rowType = NSPasteboard.PasteboardType("com.rustyfiles.sidebar-section")
    private var sections = AppSettings.sidebarSectionOrder.filter { $0 != .tags || TagsSupport.ready }
    private let table = NSTableView()
    private let scroll = NSScrollView()
    private let head = SettingsCardView(
        title: String(localized: "Sidebar sections"),
        detail: String(localized: "Drag sections to reorder the sidebar, or select a section and use Move Up or Move Down."),
        icon: nil, control: nil, drawsBackground: false)

    private final class SectionRow: NSTableRowView {
        override var isEmphasized: Bool { get { false } set {} }
    }

    private final class SectionSwitch: NSSwitch {
        var onChange: ((Bool) -> Void)?

        @objc func changed() { onChange?(state == .on) }
    }
    private lazy var up = ClosureButton(title: String(localized: "Move Up")) { [weak self] in self?.moveSelected(by: -1) }
    private lazy var down = ClosureButton(title: String(localized: "Move Down")) { [weak self] in self?.moveSelected(by: 1) }
    private lazy var reset = ClosureButton(title: String(localized: "Restore defaults")) { AppSettings.sidebarSectionOrder = AppSettings.defaultSidebarSectionOrder }
    private lazy var buttons = ControlRow([up, down, reset])
    private let sectionColumn = NSTableColumn(identifier: .init("section"))

    override init(frame: NSRect) {
        super.init(frame: frame)
        for button in [up, down, reset] { button.bezelStyle = .push }
        table.style = .inset
        table.headerView = nil
        table.rowHeight = 36
        table.intercellSpacing = .zero
        table.columnAutoresizingStyle = .firstColumnOnlyAutoresizingStyle
        table.setAccessibilityLabel(String(localized: "Sidebar sections"))
        table.addTableColumn(sectionColumn)
        table.delegate = self
        table.dataSource = self
        table.registerForDraggedTypes([Self.rowType])
        table.setDraggingSourceOperationMask(.move, forLocal: true)
        table.setDraggingSourceOperationMask([], forLocal: false)
        scroll.documentView = table
        scroll.drawsBackground = false
        table.backgroundColor = .clear
        scroll.borderType = .noBorder
        [head, scroll, buttons].forEach(addSubview)
        updateButtons()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    var minWidth: CGFloat { max(280, head.minWidth, buttons.intrinsicContentSize.width + 32) }

    private var listHeight: CGFloat { CGFloat(sections.count) * table.rowHeight + 8 }

    func height(for width: CGFloat) -> CGFloat { head.height(for: width) + listHeight + buttons.intrinsicContentSize.height + 20 }

    override func draw(_ dirtyRect: NSRect) {
        let p = Palette.of(self)
        let outline = NSBezierPath(roundedRect: bounds.insetBy(dx: 0.5, dy: 0.5), xRadius: Metrics.radius, yRadius: Metrics.radius)
        p.hover.setFill()
        outline.fill()
        p.border.setStroke()
        outline.stroke()
        p.divider.setFill()
        NSRect(x: 16, y: head.height(for: bounds.width), width: max(0, bounds.width - 32), height: 1).fill()
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        needsDisplay = true
    }

    override func layout() {
        super.layout()
        let w = bounds.width
        let h = head.height(for: w)
        head.frame = NSRect(x: 0, y: 0, width: w, height: h)
        scroll.frame = NSRect(x: 0, y: h + 1, width: w, height: listHeight)
        let size = buttons.intrinsicContentSize
        buttons.frame = NSRect(x: w - size.width - 16, y: scroll.frame.maxY + 7, width: size.width, height: size.height)
    }

    func numberOfRows(in tableView: NSTableView) -> Int { sections.count }

    func tableView(_ tableView: NSTableView, rowViewForRow row: Int) -> NSTableRowView? { SectionRow() }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        let section = sections[row]
        let label = NSTextField(labelWithString: section.title)
        label.font = Metrics.textSm
        label.lineBreakMode = .byTruncatingTail
        let button = SectionSwitch()
        button.state = AppSettings.showsSection(section) ? .on : .off
        button.target = button
        button.action = #selector(SectionSwitch.changed)
        button.onChange = { AppSettings.setShowsSection(section, $0) }
        button.setAccessibilityLabel(section.title)
        let grip = NSImageView(image: NSImage(systemSymbolName: "line.3.horizontal", accessibilityDescription: nil) ?? NSImage())
        grip.contentTintColor = .secondaryLabelColor
        grip.setAccessibilityElement(false)
        let cell = NSTableCellView()
        cell.textField = label
        for view in [grip, label, button] as [NSView] {
            view.translatesAutoresizingMaskIntoConstraints = false
            cell.addSubview(view)
        }
        NSLayoutConstraint.activate([
            grip.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 8),
            grip.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
            grip.widthAnchor.constraint(equalToConstant: 16),
            grip.heightAnchor.constraint(equalToConstant: 16),
            label.leadingAnchor.constraint(equalTo: grip.trailingAnchor, constant: 10),
            label.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
            label.trailingAnchor.constraint(lessThanOrEqualTo: button.leadingAnchor, constant: -12),
            button.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -8),
            button.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
        ])
        return cell
    }

    func tableViewSelectionDidChange(_ notification: Notification) { updateButtons() }

    func reloadOrder() {
        let row = table.selectedRow
        let selected = sections.indices.contains(row) ? sections[row] : nil
        sections = AppSettings.sidebarSectionOrder.filter { $0 != .tags || TagsSupport.ready }
        table.reloadData()
        if let selected, let index = sections.firstIndex(of: selected) {
            table.selectRowIndexes(IndexSet(integer: index), byExtendingSelection: false)
        }
        updateButtons()
    }

    private func updateButtons() {
        let row = table.selectedRow
        up.isEnabled = row > 0
        down.isEnabled = row >= 0 && row + 1 < sections.count
        reset.isEnabled = AppSettings.sidebarSectionOrder != AppSettings.defaultSidebarSectionOrder
    }

    private func moveSelected(by offset: Int) {
        let row = table.selectedRow
        guard sections.indices.contains(row), sections.indices.contains(row + offset) else { return }
        move(from: row, before: row + (offset > 0 ? 2 : -1))
    }

    private func move(from: Int, before: Int) {
        let shown = Self.moving(sections, from: from, before: before)
        guard shown != sections else { return }
        // Unavailable sections keep their slots instead of vanishing from the saved order.
        var updated = shown.makeIterator()
        let order = AppSettings.sidebarSectionOrder.map { sections.contains($0) ? (updated.next() ?? $0) : $0 }
        AppSettings.sidebarSectionOrder = order
    }

    static func moving(_ sections: [Section], from: Int, before: Int) -> [Section] {
        guard sections.indices.contains(from), (0...sections.count).contains(before) else { return sections }
        var result = sections
        let moved = result.remove(at: from)
        result.insert(moved, at: before > from ? before - 1 : before)
        return result
    }

    func tableView(_ tableView: NSTableView, pasteboardWriterForRow row: Int) -> NSPasteboardWriting? {
        let item = NSPasteboardItem()
        item.setString(String(row), forType: Self.rowType)
        return item
    }

    private func sourceRow(_ info: NSDraggingInfo) -> Int? {
        guard info.draggingSource as? NSTableView === table,
              let text = info.draggingPasteboard.string(forType: Self.rowType),
              let row = Int(text), sections.indices.contains(row) else { return nil }
        return row
    }

    func tableView(_ tableView: NSTableView, validateDrop info: NSDraggingInfo, proposedRow row: Int,
                   proposedDropOperation operation: NSTableView.DropOperation) -> NSDragOperation {
        guard let from = sourceRow(info), (0...sections.count).contains(row), row != from, row != from + 1 else { return [] }
        tableView.setDropRow(row, dropOperation: .above)
        return .move
    }

    func tableView(_ tableView: NSTableView, acceptDrop info: NSDraggingInfo, row: Int,
                   dropOperation: NSTableView.DropOperation) -> Bool {
        guard let from = sourceRow(info), dropOperation == .above else { return false }
        // Let AppKit finish the drop before reloading the table.
        let order = sections
        DispatchQueue.main.async { [weak self] in
            guard let self, self.sections == order else { return }
            self.move(from: from, before: row)
        }
        return true
    }
}
