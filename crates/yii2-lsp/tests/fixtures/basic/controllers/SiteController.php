<?php

namespace app\controllers;

use Yii;
use yii\web\Controller;

class SiteController extends Controller
{
    public function actionIndex()
    {
        $value = Yii::$app->settings->get('title');
        Yii::$app->cache->set('k', $value);
        return $this->render('index');
    }
}
