package com.agentsdock.v2.ui

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import com.agentsdock.v2.core.AgentsDockRepository
import com.agentsdock.v2.core.AndroidKeystoreTokenStore
import java.io.File

class MainActivity : ComponentActivity() {
    private lateinit var repository: AgentsDockRepository

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val dbFile = File(filesDir, "agentsdock_v2.sqlite3")
        val tokenStore = AndroidKeystoreTokenStore(applicationContext)
        repository = AgentsDockRepository(dbFile.absolutePath, tokenStore = tokenStore)
        repository.syncNow()

        setContent {
            AgentsDockRootScreen(repo = repository)
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        if (::repository.isInitialized) {
            repository.close()
        }
    }
}
