<?php
class SiteController extends CController
{
    public function actionIndex()
    {
        $this->render("index", array("name" => Yii::app()->name));
    }
}
