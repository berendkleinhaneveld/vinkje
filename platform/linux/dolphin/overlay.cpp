// Vinkje for Dolphin: sync state emblems on files in synced folders.
//
// The plugin holds no logic. It asks the Vinkje service over its local
// socket, one JSON object per line, as described in docs/protocol.md.
// Dolphin asks for overlays on its main thread, so the plugin answers from
// a cache at once and fetches what it does not know in the background.

#include <KOverlayIconPlugin>
#include <KPluginFactory>

#include <QHash>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLocalSocket>
#include <QSet>
#include <QStandardPaths>
#include <QTimer>
#include <QUrl>

class VinkjeOverlay : public KOverlayIconPlugin
{
    Q_OBJECT
    Q_PLUGIN_METADATA(IID "org.kde.overlayicon.vinkje" FILE "overlay.json")

public:
    explicit VinkjeOverlay(QObject *parent = nullptr)
        : KOverlayIconPlugin(parent)
    {
        connect(&m_socket, &QLocalSocket::readyRead, this, &VinkjeOverlay::read);
        connect(&m_socket, &QLocalSocket::connected, this, [this] {
            // Events tell us when states may have changed.
            send(QJsonObject{{QStringLiteral("id"), 0}, {QStringLiteral("method"), QStringLiteral("subscribe")}});
            flush();
        });
        connect(&m_socket, &QLocalSocket::disconnected, this, [this] {
            m_waiting.clear();
            m_buffer.clear();
        });
        m_flush.setSingleShot(true);
        m_flush.setInterval(20);
        connect(&m_flush, &QTimer::timeout, this, &VinkjeOverlay::flush);
        m_retry.setInterval(5000);
        connect(&m_retry, &QTimer::timeout, this, &VinkjeOverlay::ensureConnected);
        m_retry.start();
        ensureConnected();
    }

    QStringList getOverlays(const QUrl &url) override
    {
        if (!url.isLocalFile()) {
            return {};
        }
        const QString path = url.toLocalFile();
        const auto known = m_states.constFind(path);
        if (known == m_states.constEnd()) {
            m_asked.insert(path);
            m_flush.start();
            return {};
        }
        return emblem(*known);
    }

private:
    static QString socketPath()
    {
        const QByteArray override = qgetenv("VINKJE_SOCKET");
        if (!override.isEmpty()) {
            return QString::fromLocal8Bit(override);
        }
        const QString runtime = QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation);
        if (!runtime.isEmpty()) {
            return runtime + QStringLiteral("/vinkje/v.sock");
        }
        return QStandardPaths::writableLocation(QStandardPaths::GenericDataLocation) + QStringLiteral("/vinkje/v.sock");
    }

    static QStringList emblem(const QString &state)
    {
        if (state == QLatin1String("synced")) {
            return {QStringLiteral("emblem-checked")};
        }
        if (state == QLatin1String("syncing") || state == QLatin1String("paused")) {
            return {QStringLiteral("emblem-synchronizing")};
        }
        if (state == QLatin1String("online_only")) {
            return {QStringLiteral("emblem-remote")};
        }
        if (state == QLatin1String("error")) {
            return {QStringLiteral("emblem-important")};
        }
        return {};
    }

    void ensureConnected()
    {
        if (m_socket.state() == QLocalSocket::UnconnectedState) {
            m_socket.connectToServer(socketPath());
        }
    }

    void send(const QJsonObject &request)
    {
        m_socket.write(QJsonDocument(request).toJson(QJsonDocument::Compact) + '\n');
    }

    // Asks for everything Dolphin wanted since the last flush, in one request.
    void flush()
    {
        if (m_socket.state() != QLocalSocket::ConnectedState || m_asked.isEmpty()) {
            return;
        }
        const QStringList paths(m_asked.cbegin(), m_asked.cend());
        m_asked.clear();
        const int id = ++m_nextId;
        m_waiting.insert(id, paths);
        send(QJsonObject{
            {QStringLiteral("id"), id},
            {QStringLiteral("method"), QStringLiteral("status")},
            {QStringLiteral("params"), QJsonObject{{QStringLiteral("paths"), QJsonArray::fromStringList(paths)}}},
        });
    }

    void read()
    {
        m_buffer += m_socket.readAll();
        int end;
        while ((end = m_buffer.indexOf('\n')) >= 0) {
            const QJsonObject message = QJsonDocument::fromJson(m_buffer.left(end)).object();
            m_buffer.remove(0, end + 1);
            if (message.contains(QStringLiteral("event"))) {
                // Something changed: ask again about every file on show.
                for (auto it = m_states.cbegin(); it != m_states.cend(); ++it) {
                    m_asked.insert(it.key());
                }
                m_flush.start();
                continue;
            }
            const QStringList paths = m_waiting.take(message.value(QStringLiteral("id")).toInt());
            const QJsonArray states = message.value(QStringLiteral("result")).toObject().value(QStringLiteral("states")).toArray();
            for (int i = 0; i < paths.size() && i < states.size(); ++i) {
                const QString state = states.at(i).toObject().value(QStringLiteral("state")).toString();
                const QString before = m_states.value(paths.at(i));
                m_states.insert(paths.at(i), state);
                if (state != before) {
                    Q_EMIT overlaysChanged(QUrl::fromLocalFile(paths.at(i)), emblem(state));
                }
            }
            // Keep the cache from growing without bound in a long session.
            if (m_states.size() > 20000) {
                m_states.clear();
            }
        }
    }

    QLocalSocket m_socket;
    QByteArray m_buffer;
    QTimer m_flush;
    QTimer m_retry;
    QHash<QString, QString> m_states;
    QSet<QString> m_asked;
    QHash<int, QStringList> m_waiting;
    int m_nextId = 0;
};

#include "overlay.moc"
