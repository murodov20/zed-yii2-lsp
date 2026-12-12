<?php
return [
    'id' => 'app-backend',
    'basePath' => dirname(__DIR__),
    'controllerNamespace' => 'backend\controllers',
    'components' => [
        'user' => [
            'identityClass' => 'common\models\Admin',
        ],
        'cache' => [
            'class' => 'yii\redis\Cache',
        ],
        'storage' => new \yii\helpers\UnsetArrayValue(),
    ],
];
