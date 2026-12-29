(() => {
    try {
        let node = document.activeElement;
        while (node) {
            if (node.shadowRoot && node.shadowRoot.activeElement) {
                node = node.shadowRoot.activeElement;
                continue;
            }
            const tag = node.localName;
            if (tag !== 'iframe' && tag !== 'frame') break;
            let inner = null;
            try {
                inner = node.contentDocument;
            } catch (_) {}
            if (!inner) return 'embedded';
            node = inner.activeElement;
        }
        if (!node) return 'none';
        const tag = node.localName;
        if (tag === 'textarea') return 'text';
        if (tag === 'input') {
            const other = ['button', 'checkbox', 'color', 'file', 'hidden', 'image', 'radio', 'range', 'reset', 'submit'];
            if (node.type === 'password') return 'password';
            return other.includes(node.type) ? 'none' : 'text';
        }
        if (node.isContentEditable) return 'text';
        // A closed shadow root hides its field, and only its host is visible here.
        return tag.includes('-') && !node.shadowRoot ? 'embedded' : 'none';
    } catch (_) {
        return 'none';
    }
})()
